//! A manual lookup owns a connected UDP socket, so ICMP errors belong to exactly
//! that lookup. Shared sockets cannot attribute them safely to one remote peer.
use super::AddressProbeError;
use quinn::{AsyncUdpSocket, UdpPoller, udp};
use std::{
    io,
    net::SocketAddr,
    pin::Pin,
    sync::{Arc, Mutex},
    task::{Context, Poll},
};

#[derive(Debug)]
pub(super) struct Socket {
    inner: Arc<dyn AsyncUdpSocket>,
    pub error: Mutex<Option<AddressProbeError>>,
    wake: Arc<tokio::sync::Notify>,
    #[cfg(target_os = "linux")]
    errqueue: std::os::fd::OwnedFd,
}
impl Socket {
    pub fn new(
        address: SocketAddr,
        wake: Arc<tokio::sync::Notify>,
        errors: crate::qos::SendErrors,
    ) -> io::Result<Arc<Self>> {
        let socket = std::net::UdpSocket::bind((std::net::Ipv4Addr::UNSPECIFIED, 0))?;
        socket.connect(address)?;
        socket.set_nonblocking(true)?;
        crate::qos::set_service_type(&socket, crate::qos::ServiceType::Voice);
        // Quinn only surfaces a connected UDP socket's ICMP error on its next
        // send, which is a PTO (~1 s) away. Ask Linux to queue the error so a
        // manual lookup can fail as soon as the network reports it.
        #[cfg(target_os = "linux")]
        let errqueue = {
            use std::os::fd::AsRawFd;
            let duplicate: std::os::fd::OwnedFd = socket.try_clone()?.into();
            let enabled: libc::c_int = 1;
            // SAFETY: live duplicate descriptor; a valid option value and its
            // exact length are passed, and setsockopt only reads them.
            let result = unsafe {
                libc::setsockopt(
                    duplicate.as_raw_fd(),
                    libc::IPPROTO_IP,
                    libc::IP_RECVERR,
                    (&enabled as *const libc::c_int).cast(),
                    std::mem::size_of::<libc::c_int>() as libc::socklen_t,
                )
            };
            if result != 0 {
                return Err(io::Error::last_os_error());
            }
            duplicate
        };
        Ok(Arc::new(Self {
            inner: crate::qos::observe_udp_socket(crate::qos::wrap_probe_socket(socket)?, errors),
            error: Mutex::new(None),
            wake,
            #[cfg(target_os = "linux")]
            errqueue,
        }))
    }
    /// Drain one queued ICMP error (Linux `IP_RECVERR`). Reading the error
    /// queue never consumes payload data, so Quinn's handshake is untouched.
    #[cfg(target_os = "linux")]
    pub(super) fn poll_icmp_error(&self) {
        use std::os::fd::AsRawFd;
        let mut payload = [0u8; 256];
        let mut control = [0u8; 512];
        let mut iov = libc::iovec {
            iov_base: payload.as_mut_ptr().cast(),
            iov_len: payload.len(),
        };
        // SAFETY: all-zero is a valid msghdr; every pointer/length below points
        // at live stack storage for the duration of the call.
        let mut message: libc::msghdr = unsafe { std::mem::zeroed() };
        message.msg_iov = &mut iov;
        message.msg_iovlen = 1;
        message.msg_control = control.as_mut_ptr().cast();
        message.msg_controllen = control.len();
        // SAFETY: valid descriptor and initialized message; MSG_ERRQUEUE reads
        // only the socket error queue and does not dequeue payload data.
        let length = unsafe {
            libc::recvmsg(
                self.errqueue.as_raw_fd(),
                &mut message,
                libc::MSG_ERRQUEUE | libc::MSG_DONTWAIT,
            )
        };
        if length < 0 {
            return;
        }
        // SAFETY: msg_control points at live storage filled by recvmsg above.
        let mut header = unsafe { libc::CMSG_FIRSTHDR(&message as *const libc::msghdr) };
        while !header.is_null() {
            // SAFETY: header was produced by the kernel for the control buffer.
            let control = unsafe { &*header };
            if control.cmsg_level == libc::IPPROTO_IP && control.cmsg_type == libc::IP_RECVERR {
                // SAFETY: IP_RECVERR control data is a sock_extended_err; read
                // it unaligned, since CMSG_DATA has no stronger alignment.
                let detail =
                    unsafe { std::ptr::read_unaligned(libc::CMSG_DATA(header).cast::<libc::sock_extended_err>()) };
                let error = AddressProbeError::from_io(&io::Error::from_raw_os_error(detail.ee_errno as i32));
                let mut slot = self.error.lock().expect("probe socket error");
                if slot.is_none() {
                    *slot = Some(error);
                }
                self.wake.notify_one();
                return;
            }
            // SAFETY: header belongs to the same control buffer.
            header = unsafe { libc::CMSG_NXTHDR(&message as *const libc::msghdr, header) };
        }
    }
    fn observe<T>(&self, result: io::Result<T>) -> io::Result<T> {
        if let Err(error) = &result
            && !matches!(error.kind(), io::ErrorKind::WouldBlock | io::ErrorKind::Interrupted)
        {
            *self.error.lock().expect("probe socket error") = Some(AddressProbeError::from_io(error));
            self.wake.notify_one();
        }
        result
    }
}
impl AsyncUdpSocket for Socket {
    fn create_io_poller(self: Arc<Self>) -> Pin<Box<dyn UdpPoller>> {
        self.inner.clone().create_io_poller()
    }
    fn try_send(&self, transmit: &udp::Transmit<'_>) -> io::Result<()> {
        self.observe(self.inner.try_send(transmit))
    }
    fn poll_recv(
        &self,
        cx: &mut Context<'_>,
        bufs: &mut [io::IoSliceMut<'_>],
        meta: &mut [udp::RecvMeta],
    ) -> Poll<io::Result<usize>> {
        self.inner.poll_recv(cx, bufs, meta).map(|result| self.observe(result))
    }
    fn local_addr(&self) -> io::Result<SocketAddr> {
        self.inner.local_addr()
    }
    fn may_fragment(&self) -> bool {
        self.inner.may_fragment()
    }
    fn max_transmit_segments(&self) -> usize {
        self.inner.max_transmit_segments()
    }
    fn max_receive_segments(&self) -> usize {
        self.inner.max_receive_segments()
    }
}
