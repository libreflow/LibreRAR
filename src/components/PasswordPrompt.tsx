import { fileNameOf } from "../lib/format";
import { useModalDialog } from "../lib/useModalDialog";

interface PasswordPromptProps {
  path: string;
  action: "open" | "extract" | "test";
  busy: boolean;
  password: string;
  onPasswordChange: (password: string) => void;
  onRetry: () => void;
  onCancel: () => void;
}

/** Prompt de mot de passe modal, avec focus piégé et validation par Entrée. */
export default function PasswordPrompt({
  path,
  action,
  busy,
  password,
  onPasswordChange,
  onRetry,
  onCancel,
}: PasswordPromptProps) {
  const dialogRef = useModalDialog(onCancel);
  const title =
    action === "extract"
      ? `Extraction de « ${fileNameOf(path)} » impossible — mot de passe requis ?`
      : action === "test"
        ? `Test de « ${fileNameOf(path)} » impossible — mot de passe requis ?`
        : `Lecture de « ${fileNameOf(path)} » impossible — mot de passe requis ?`;

  return (
    <div
      className="modal-backdrop password-backdrop"
      onClick={(event) => {
        if (event.target === event.currentTarget) onCancel();
      }}
    >
      <div
        className="password-prompt"
        role="dialog"
        aria-modal="true"
        aria-label={title}
        tabIndex={-1}
        ref={dialogRef}
        onClick={(event) => event.stopPropagation()}
      >
        <span className="password-prompt-label">{title}</span>
      <input
        type="password"
        placeholder="Mot de passe"
        autoFocus
        value={password}
        disabled={busy}
        onChange={(event) => onPasswordChange(event.target.value)}
        onKeyDown={(event) => {
          if (event.key === "Enter" && !busy) onRetry();
        }}
        aria-label="Mot de passe de l'archive"
      />
      <button className="primary" disabled={busy} onClick={onRetry}>
        Réessayer
      </button>
        <button className="ghost" onClick={onCancel} disabled={busy}>
          Annuler
        </button>
      </div>
    </div>
  );
}
