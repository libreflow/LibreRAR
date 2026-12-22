import { useEffect, useRef } from "react";

/**
 * Comportement commun des fenêtres modales : focus déplacé dans la boîte à
 * l'ouverture, piège de focus (Tab et Maj+Tab restent à l'intérieur),
 * fermeture par Échap, et focus restitué à l'élément d'ouverture à la
 * fermeture. L'effet tourne une seule fois (montage) : le retour de focus
 * ne doit pas viser un élément intérieur à la boîte disparue, et les
 * identités de callbacks parents n'y changent rien.
 */
export function useModalDialog(onClose: () => void) {
  const dialogRef = useRef<HTMLDivElement>(null);
  const onCloseRef = useRef(onClose);

  // Assigné en effet (jamais pendant le rendu) : la fermeture vue par le
  // gestionnaire est toujours la dernière identité passée par le parent.
  useEffect(() => {
    onCloseRef.current = onClose;
  }, [onClose]);

  useEffect(() => {
    // Élément ayant ouvert la modale : restitué à la fermeture.
    const previouslyFocused =
      document.activeElement instanceof HTMLElement
        ? document.activeElement
        : null;
    dialogRef.current?.focus();

    const onKeyDown = (event: KeyboardEvent) => {
      const dialog = dialogRef.current;
      if (!dialog) return;
      // Si plusieurs modales sont montées, seule la dernière est active.
      // Les autres ne doivent ni se fermer ni piéger le focus en même temps.
      const modals = document.querySelectorAll<HTMLElement>(
        '[role="dialog"][aria-modal="true"]',
      );
      if (modals.length > 0 && modals[modals.length - 1] !== dialog) return;
      if (event.key === "Escape") {
        event.preventDefault();
        onCloseRef.current();
        return;
      }
      if (event.key !== "Tab") return;
      const focusables = Array.from(
        dialog.querySelectorAll<HTMLElement>(
          "button, input, select, textarea, [href], [tabindex]:not([tabindex='-1'])",
        ),
      ).filter((element) => !element.hasAttribute("disabled"));
      if (focusables.length === 0) {
        event.preventDefault();
        dialog.focus();
        return;
      }
      const first = focusables[0]!;
      const last = focusables[focusables.length - 1]!;
      const active = document.activeElement;
      if (!dialog.contains(active)) {
        event.preventDefault();
        (event.shiftKey ? last : first).focus();
      } else if (
        event.shiftKey &&
        (active === first || active === dialog)
      ) {
        event.preventDefault();
        last.focus();
      } else if (!event.shiftKey && active === last) {
        event.preventDefault();
        first.focus();
      }
    };

    document.addEventListener("keydown", onKeyDown);
    return () => {
      document.removeEventListener("keydown", onKeyDown);
      previouslyFocused?.focus();
    };
  }, []);

  return dialogRef;
}
