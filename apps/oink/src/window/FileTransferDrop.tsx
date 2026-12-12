import { useEffect, useState } from 'react';

type Phase = 'idle' | 'over' | 'sending' | 'sent' | 'error';
type Dropped = { ok: boolean; count: number; message?: string | null };

/**
 * 文件传送区：把文件拖进这个窗口，Oink 会像文件管理器复制一样把它们放进
 * 剪贴板，现有的剪贴板同步管线随即把内容送到其它电脑。
 *
 * Wayland 不允许应用向别的应用注入拖拽，但允许用户把文件拖进我们自己的
 * 窗口；这是跨设备拖放在 Wayland 上唯一可行的形态。
 *
 * 实际的 drop 由 Rust 侧的 GTK 信号处理（wry 的 Drop 事件在窗口内放下时
 * 不会发出），这里只负责高亮与结果展示。
 */
export function FileTransferDrop() {
  const [phase, setPhase] = useState<Phase>('idle');
  const [count, setCount] = useState(0);
  const [message, setMessage] = useState('');
  useEffect(() => {
    let disposed = false;
    const stops: (() => void)[] = [];
    void import('@tauri-apps/api/webview')
      .then(async ({ getCurrentWebview }) => {
        const stop = await getCurrentWebview().onDragDropEvent((event) => {
          const payload = event.payload;
          if (payload.type === 'enter') {
            setPhase('over');
            setCount(payload.paths.length);
            setMessage('');
          } else if (payload.type === 'leave') {
            setPhase((current) => (current === 'over' ? 'idle' : current));
          }
        });
        if (disposed) stop();
        else stops.push(stop);
      })
      .catch((error) => {
        setPhase('error');
        setMessage(String(error));
      });
    void import('@tauri-apps/api/event')
      .then(async ({ listen }) => {
        const stop = await listen<Dropped>('oink-files-dropped', (event) => {
          const reply = event.payload;
          if (reply.ok) {
            setPhase('sent');
            setCount(reply.count);
            setMessage('已放入剪贴板并开始同步；请在另一台电脑上粘贴。');
          } else {
            setPhase('error');
            setMessage(reply.message || '没有成功写入剪贴板。');
          }
        });
        if (disposed) stop();
        else stops.push(stop);
      })
      .catch((error) => {
        setPhase('error');
        setMessage(String(error));
      });
    return () => {
      disposed = true;
      stops.forEach((stop) => stop());
    };
  }, []);
  return (
    <div className={`transfer-drop transfer-drop--${phase}`}>
      <div className="transfer-drop__area" role="button" aria-label="把文件拖到这里">
        <strong>
          {phase === 'sent'
            ? '已发送'
            : phase === 'sending'
              ? '正在写入剪贴板…'
              : phase === 'error'
                ? '没有成功'
                : '把文件拖到这里'}
        </strong>
        <span>{message || (count ? `${count} 个文件` : '拖入后会自动复制到剪贴板，并同步到组内其它电脑')}</span>
      </div>
    </div>
  );
}