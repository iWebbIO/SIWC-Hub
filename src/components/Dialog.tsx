import { useLayoutEffect, useRef, type ReactNode } from "react";
import { X } from "lucide-react";

export function Dialog({
  title,
  children,
  onClose,
  locked = false,
  wide = false,
}: {
  title: string;
  children: ReactNode;
  onClose: () => void;
  locked?: boolean;
  wide?: boolean;
}) {
  const ref = useRef<HTMLDialogElement>(null);
  useLayoutEffect(() => {
    const el = ref.current!;
    el.showModal();
    el.querySelector("input")?.select();
    return () => el.close();
  }, []);
  return (
    <dialog
      ref={ref}
      className={wide ? "wide" : ""}
      aria-label={title}
      onCancel={(event) => {
        event.preventDefault();
        if (!locked) onClose();
      }}
      // Handling Escape here keeps the browser from closing the dialog itself:
      // it honours a prevented cancel only once.
      onKeyDown={(event) => {
        if (event.key !== "Escape") return;
        event.preventDefault();
        if (!locked && !event.repeat) onClose();
      }}
      // If it closes natively anyway, React still shows it: put it back.
      onClose={() => {
        const el = ref.current;
        if (!el?.isConnected || el.open) return;
        el.showModal();
        if (!locked) onClose();
      }}
    >
      <div className="modal-head">
        <h2>{title}</h2>
        <button className="icon" aria-label="Close dialog" disabled={locked} onClick={onClose}>
          <X size={16} />
        </button>
      </div>
      <div className="modal-body">{children}</div>
    </dialog>
  );
}
