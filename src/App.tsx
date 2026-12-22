import { useCallback, useEffect, useRef, useState } from "react";
import { getCurrentWebview } from "@tauri-apps/api/webview";
import { listen } from "@tauri-apps/api/event";
import { open, save } from "@tauri-apps/plugin-dialog";
import { openPath } from "@tauri-apps/plugin-opener";
import type {
  ArchiveEntry,
  ArchiveFormat,
  CreateFormat,
  OperationResult,
  Status,
} from "./types";
import type { RecentArchive } from "./lib/history";
import { fileNameOf, formatBytes, formatDuration } from "./lib/format";
import { sortEntries, implicitDirectories } from "./lib/entries";
import {
  asAppError,
  cancelOperation,
  createSevenz,
  createTar,
  createZip,
  detectFormat,
  extractArchive,
  listArchive,
  splitArchive,
  testArchive,
  previewEntry,
  checksumArchive,
  exportChecksum,
  type OperationProgress,
} from "./lib/archiveApi";
import { isTauri } from "./lib/platform";
import { ensureVolumeBase, isVolumePartName } from "./lib/volumes";
import { clearHistory, loadHistory, pushRecentArchive } from "./lib/history";
import {
  createPasswordError,
  effectiveCreatePassword,
} from "./lib/createPassword";
import { ensureCreateExtension } from "./lib/createExtension";
import { loadSettings, saveSettings, type AppSettings } from "./lib/settings";
import { startChiptune } from "./lib/chiptune";
import DropZone from "./components/DropZone";
import ArchiveView from "./components/ArchiveView";
import CreatePanel from "./components/CreatePanel";
import SettingsPanel from "./components/SettingsPanel";
import SplitPanel from "./components/SplitPanel";
import PreviewModal, { type PreviewData } from "./components/PreviewModal";
import PasswordPrompt from "./components/PasswordPrompt";
import BalatroPopup, { pickPraise } from "./components/BalatroPopup";
import {
  CircleCheckIcon,
  CircleXIcon,
  InfoIcon,
  LogoIcon,
  SettingsIcon,
  XIcon,
} from "./components/Icons";

interface OpenArchive {
  path: string;
  name: string;
  format: ArchiveFormat;
  entries: ArchiveEntry[];
}

type PendingAction =
  | { kind: "open"; path: string }
  | { kind: "extract"; path: string; destDir: string; selection: string[] }
  | { kind: "test"; path: string };

const ARCHIVE_FILTERS = [
  {
    name: "Archives",
    extensions: [
      "zip",
      "rar",
      "7z",
      "jar",
      "001",
      "gz",
      "tgz",
      "xz",
      "txz",
      "zst",
      "tzst",
      "tar",
    ],
  },
];

const STATUS_ICONS = {
  info: InfoIcon,
  success: CircleCheckIcon,
  error: CircleXIcon,
} as const;

// Les messages d'information/succès disparaissent seuls ; les erreurs
// restent jusqu'à fermeture manuelle.
const STATUS_AUTO_DISMISS_MS = 6000;

export default function App() {
  const [archive, setArchive] = useState<OpenArchive | null>(null);
  const [archiveRevision, setArchiveRevision] = useState(0);
  const [busy, setBusy] = useState(false);
  const [busyAction, setBusyAction] = useState<string | null>(null);
  const [status, setStatus] = useState<Status | null>(null);
  const [creating, setCreating] = useState(false);
  const [sources, setSources] = useState<string[]>([]);
  // Format de l'archive créée (ZIP par défaut, 7z disponible).
  const [createFormat, setCreateFormat] = useState<CreateFormat>("zip");
  // Chiffrement de l'archive créée (AES-256) : activation + saisie.
  const [encryptionEnabled, setEncryptionEnabled] = useState(false);
  const [createPassword, setCreatePassword] = useState("");
  const [createPasswordConfirm, setCreatePasswordConfirm] = useState("");
  const createPwdError = createPasswordError(
    encryptionEnabled,
    createPassword,
    createPasswordConfirm,
  );

  // Le TAR (gz/zst) ne propose aucun chiffrement : si l'utilisateur avait
  // activé la protection pour un autre format, on la désactive au moment
  // du changement — jamais d'archive créée en clair en croyant qu'elle
  // est protégée.
  const changeCreateFormat = useCallback((format: CreateFormat) => {
    setCreateFormat(format);
    if (format === "targz" || format === "tarzst") {
      setEncryptionEnabled(false);
      setCreatePassword("");
      setCreatePasswordConfirm("");
    }
  }, []);
  const [settings, setSettings] = useState<AppSettings>(() => loadSettings());
  const [settingsOpen, setSettingsOpen] = useState(false);
  // Découpe en volumes : modale de choix de la taille des parties.
  const [splitOpen, setSplitOpen] = useState(false);
  // Aperçu d'une entrée (texte/image), sans extraction.
  const [preview, setPreview] = useState<PreviewData | null>(null);
  // Archives récemment ouvertes (stockage local).
  const [history, setHistory] = useState<RecentArchive[]>(() => loadHistory());
  const [confirmClose, setConfirmClose] = useState(false);
  // Action à rejouer après une erreur de mot de passe. L'union discriminée
  // évite de transformer un test en simple listing ou de rejouer une
  // extraction périmée.
  const [pendingAction, setPendingAction] = useState<PendingAction | null>(null);
  const [pendingPassword, setPendingPassword] = useState("");
  // Easter egg : dernier résultat d'opération, affiché par la séquence « JIMBO ».
  const [lastResult, setLastResult] = useState<OperationResult | null>(null);
  const [showBalatro, setShowBalatro] = useState(false);
  const [balatroPraise, setBalatroPraise] = useState("EXCELLENT !");
  // Mode Balatro complet (thème animé), basculé par la séquence « JIMBO ».
  const [balatroMode, setBalatroMode] = useState(false);
  // Opérations longues : progression (barre) et annulation. `cancellable`
  // distingue les opérations annulables (extraction, création) du listing,
  // qui ne consulte pas les jetons d'annulation.
  const [progress, setProgress] = useState<OperationProgress | null>(null);
  const [cancellable, setCancellable] = useState(false);
  const [extractDest, setExtractDest] = useState<string | null>(null);
  const opIdRef = useRef("");
  const operationGenerationRef = useRef(0);
  const operationIdCounterRef = useRef(0);
  // Le handler de glisser-déposer doit ignorer les drops pendant une
  // opération même quand sa closure est déjà enregistrée.
  const busyRef = useRef(false);
  useEffect(() => {
    busyRef.current = busy;
  }, [busy]);

  // Progression émise par le backend, filtrée sur l'opération en cours.
  useEffect(() => {
    const unlisten = listen<OperationProgress>(
      "operation-progress",
      (event) => {
        if (event.payload.id === opIdRef.current) {
          setProgress(event.payload);
        }
      },
    );
    return () => {
      void unlisten.then((fn) => fn());
    };
  }, []);

  /** Démarre une opération annulable : nouvel identifiant d'annulation. */
  const beginOperation = () => {
    let id: string;
    try {
      id = crypto.randomUUID();
    } catch {
      // Un contexte non sécurisé ou un navigateur sans randomUUID ne doit
      // pas laisser l’UI bloquée avant l’entrée dans le try des opérations.
      id = `op-${Date.now()}-${++operationIdCounterRef.current}`;
    }
    opIdRef.current = id;
    setProgress(null);
    setCancellable(true);
    return id;
  };

  /** Purge les états liés à l'archive courante, sans toucher à ses données. */
  const resetArchiveSession = useCallback(() => {
    setPendingAction(null);
    setPendingPassword("");
    setConfirmClose(false);
    setPreview(null);
    setSplitOpen(false);
    setSettingsOpen(false);
    setExtractDest(null);
  }, []);

  const startUiOperation = useCallback((action = "operation") => {
    const generation = ++operationGenerationRef.current;
    // Invalide aussi les événements de progression de l'opération précédente.
    opIdRef.current = "";
    busyRef.current = true;
    setBusy(true);
    setBusyAction(action);
    setProgress(null);
    setCancellable(false);
    // Une nouvelle opération ne doit pas réutiliser le prompt ou le lien
    // vers un dossier d'extraction d'une session précédente.
    setPendingAction(null);
    setPendingPassword("");
    setPreview(null);
    setSplitOpen(false);
    setSettingsOpen(false);
    setExtractDest(null);
    return generation;
  }, []);

  const finishUiOperation = useCallback((generation: number) => {
    if (operationGenerationRef.current !== generation) return;
    busyRef.current = false;
    setBusy(false);
    setBusyAction(null);
    setProgress(null);
    setCancellable(false);
  }, []);

  const isCurrentUiOperation = useCallback(
    (generation: number) => operationGenerationRef.current === generation,
    [],
  );

  const reportNativeError = useCallback((action: string, error: unknown) => {
    setStatus({
      kind: "error",
      message: `${action} : ${asAppError(error).message}`,
    });
  }, []);

  const updateSettings = useCallback((next: AppSettings) => {
    setSettings(next);
    if (!saveSettings(next)) {
      setStatus({
        kind: "error",
        message: "Impossible d'enregistrer les paramètres localement.",
      });
    }
  }, []);

  const copyText = useCallback(
    async (text: string) => {
      try {
        await navigator.clipboard.writeText(text);
      } catch (error) {
        reportNativeError("Impossible de copier dans le presse-papiers", error);
      }
    },
    [reportNativeError],
  );

  const revealFolder = useCallback(
    async (path: string) => {
      try {
        await openPath(path);
      } catch (error) {
        reportNativeError("Impossible d'ouvrir le dossier", error);
      }
    },
    [reportNativeError],
  );

  const cancelCurrentOperation = useCallback(async () => {
    try {
      await cancelOperation(opIdRef.current);
    } catch (error) {
      reportNativeError("Impossible d'annuler l'opération", error);
    }
  }, [reportNativeError]);

  // Thème : attribut data-theme sur <html> ; absent => suit le système.
  useEffect(() => {
    const root = document.documentElement;
    if (settings.theme === "system") {
      delete root.dataset.theme;
    } else {
      root.dataset.theme = settings.theme;
    }
  }, [settings.theme]);

  // Effets CRT : scanlines désactivables (lisibilité) via data-crt="off".
  useEffect(() => {
    const root = document.documentElement;
    if (settings.crtEffects) {
      delete root.dataset.crt;
    } else {
      root.dataset.crt = "off";
    }
  }, [settings.crtEffects]);

  // Mode Balatro : attribut data-mode sur <html> (palette + fond animé).
  useEffect(() => {
    const root = document.documentElement;
    if (balatroMode) {
      root.dataset.mode = "balatro";
    } else {
      delete root.dataset.mode;
    }
  }, [balatroMode]);

  // Mode Balatro : boucle chiptune originale en fond sonore.
  useEffect(() => {
    if (!balatroMode) return;
    const stopChiptune = startChiptune();
    return stopChiptune;
  }, [balatroMode]);

  // Réarmement de la confirmation de fermeture après 3 s sans clic.
  useEffect(() => {
    if (!confirmClose) return;
    const timer = window.setTimeout(() => setConfirmClose(false), 3000);
    return () => window.clearTimeout(timer);
  }, [confirmClose]);

  // Fermeture automatique des messages d'information/succès.
  useEffect(() => {
    if (!status || status.kind === "error" || !settings.autoDismissStatus)
      return;
    const timer = window.setTimeout(
      () => setStatus(null),
      STATUS_AUTO_DISMISS_MS,
    );
    return () => window.clearTimeout(timer);
  }, [status, settings.autoDismissStatus]);

  const closeArchive = () => {
    if (settings.confirmBeforeClose && !confirmClose) {
      setConfirmClose(true);
      return;
    }
    // Réarme la confirmation : la prochaine archive ne doit pas se
    // fermer en un seul clic tant que le délai n'est pas écoulé.
    resetArchiveSession();
    setStatus(null);
    setCreating(false);
    setArchive(null);
  };

  const openArchive = useCallback(
    async (
      path: string,
      password: string | null = null,
      announce = true,
    ): Promise<boolean> => {
      const name = fileNameOf(path);
      const format = detectFormat(name);
      if (!format) {
        setStatus({
          kind: "error",
          message: `Format non pris en charge : ${name}`,
        });
        return false;
      }
      resetArchiveSession();
      // Le listing n'est ni annulable ni progressive : masque le bouton
      // ANNULER d'une opération précédente (ex. création terminée).
      const generation = startUiOperation("open");
      if (announce) setStatus(null);
      try {
        const rawEntries = await listArchive(path, password);
        if (!isCurrentUiOperation(generation)) return false;
        const entries = sortEntries(implicitDirectories(rawEntries));
        setArchive({ path, name, format, entries });
        setArchiveRevision((revision) => revision + 1);
        setHistory(pushRecentArchive(path));
        setPendingAction(null);
        setPendingPassword("");
        // Une ouverture réussie doit sortir du mode création, sinon le
        // CreatePanel masque l'archive qui vient d'être chargée.
        setCreating(false);
        if (announce) {
          setStatus({
            kind: "info",
            message: `${entries.filter((e) => !e.isDir).length} fichier(s) — ${name}`,
          });
        }
        return true;
      } catch (error) {
        if (!isCurrentUiOperation(generation)) return false;
        const appError = asAppError(error);
        setStatus({
          kind: "error",
          message: `Impossible de lire l'archive : ${appError.message}`,
        });
        // Le prompt de mot de passe n'apparaît que si le backend signale
        // un mot de passe manquant/incorrect (pas pour un fichier corrompu).
        if (appError.kind === "passwordRequired") {
          setPendingAction({ kind: "open", path });
        }
        return false;
      } finally {
        finishUiOperation(generation);
      }
    },
    [
      resetArchiveSession,
      startUiOperation,
      finishUiOperation,
      isCurrentUiOperation,
    ],
  );

  const chooseArchive = useCallback(async () => {
    if (busyRef.current) return;
    const generation = startUiOperation("open");
    try {
      const path = await open({ multiple: false, filters: ARCHIVE_FILTERS });
      if (!isCurrentUiOperation(generation)) return;
      if (typeof path === "string" && path.length > 0) {
        await openArchive(path);
      }
    } catch (error) {
      if (isCurrentUiOperation(generation)) {
        reportNativeError("Impossible d'ouvrir le dialogue", error);
      }
    } finally {
      finishUiOperation(generation);
    }
  }, [
    openArchive,
    startUiOperation,
    finishUiOperation,
    isCurrentUiOperation,
    reportNativeError,
  ]);

  // Glisser-déposer d'une archive sur la fenêtre (Tauri uniquement).
  // Seule la première archive est ouverte.
  useEffect(() => {
    if (!isTauri()) return;
    const unlisten = getCurrentWebview().onDragDropEvent((event) => {
      if (event.payload.type !== "drop") return;
      const paths = event.payload.paths;
      const path = paths[0];
      if (!path) return;
      if (busyRef.current) {
        setStatus({
          kind: "info",
          message:
            "Opération en cours — impossible d'ouvrir une autre archive.",
        });
        return;
      }
      void (async () => {
        const opened = await openArchive(path);
        if (paths.length > 1 && opened) {
          setStatus({
            kind: "info",
            message: `${paths.length} éléments déposés — seule « ${fileNameOf(path)} » a été ouverte.`,
          });
        }
      })();
    });
    return () => {
      void unlisten.then((fn) => fn());
    };
  }, [openArchive]);

  const handleExtract = useCallback(
    async (
      destDir: string,
      password: string | null,
      selection: string[],
      path: string,
    ) => {
      if (!path || busyRef.current) return;
      const generation = startUiOperation("extract");
      const id = beginOperation();
      setStatus(null);
      setExtractDest(null);
      try {
        const result = await extractArchive(
          id,
          path,
          destDir,
          password,
          selection.length > 0 ? selection : null,
        );
        if (!isCurrentUiOperation(generation)) return;
        setStatus({
          kind: "success",
          message: `${result.files} fichier(s) · ${formatBytes(result.bytes)} extraits en ${formatDuration(result.elapsedMs)} vers ${destDir}`,
        });
        setLastResult(result);
        setExtractDest(destDir);
        setPendingAction(null);
        setPendingPassword("");
      } catch (error) {
        if (!isCurrentUiOperation(generation)) return;
        const appError = asAppError(error);
        if (appError.kind === "cancelled") {
          setStatus({ kind: "info", message: "Extraction annulée." });
        } else {
          setStatus({
            kind: "error",
            message: `Échec de l'extraction : ${appError.message}`,
          });
          if (appError.kind === "passwordRequired") {
            setPendingAction({ kind: "extract", path, destDir, selection });
          }
        }
      } finally {
        finishUiOperation(generation);
      }
    },
    [startUiOperation, finishUiOperation, isCurrentUiOperation],
  );

  const handleCreate = useCallback(
    async (
      dest: string,
      sources: string[],
      password: string | null,
      format: CreateFormat,
    ) => {
      if (busyRef.current) return;
      const generation = startUiOperation("create");
      const id = beginOperation();
      setStatus(null);
      // Le TAR ne sait pas chiffrer : le mot de passe éventuel est
      // explicitement ignoré, jamais silencieusement.
      const effective =
        format === "targz" || format === "tarzst" ? null : password;
      try {
        const result =
          format === "sevenz"
            ? await createSevenz(id, dest, sources, effective)
            : format === "targz" || format === "tarzst"
              ? await createTar(id, dest, sources, format)
              : await createZip(id, dest, sources, effective);
        if (!isCurrentUiOperation(generation)) return;
        setStatus({
          kind: "success",
          message: `${result.files} fichier(s) · ${formatBytes(result.bytes)} compressé(s) en ${formatDuration(result.elapsedMs)} → ${dest}${
            effective ? " (chiffrée AES-256)" : ""
          }`,
        });
        setLastResult(result);
        setCreating(false);
        // Ouverture silencieuse avec le mot de passe éventuel : une 7z
        // chiffrée a son en-tête protégé, le listing l'exige donc.
        await openArchive(dest, password, false);
      } catch (error) {
        if (!isCurrentUiOperation(generation)) return;
        const appError = asAppError(error);
        if (appError.kind === "cancelled") {
          setStatus({ kind: "info", message: "Création annulée." });
        } else {
          setStatus({
            kind: "error",
            message: `Échec de la création : ${appError.message}`,
          });
        }
      } finally {
        finishUiOperation(generation);
      }
    },
    [
      openArchive,
      startUiOperation,
      finishUiOperation,
      isCurrentUiOperation,
    ],
  );

  // Test d'intégrité : vérifie toutes les entrées (CRC) sans extraction.
  const handleTest = useCallback(
    async (password: string | null, path: string) => {
      if (!path || busyRef.current) return;
      const generation = startUiOperation("test");
      const id = beginOperation();
      setStatus(null);
      try {
        const result = await testArchive(id, path, password);
        if (!isCurrentUiOperation(generation)) return;
        setStatus({
          kind: "success",
          message: `${fileNameOf(path)} est intègre — ${result.files} fichier(s) · ${formatBytes(result.bytes)} vérifiés en ${formatDuration(result.elapsedMs)}`,
        });
        setPendingAction(null);
        setPendingPassword("");
      } catch (error) {
        if (!isCurrentUiOperation(generation)) return;
        const appError = asAppError(error);
        if (appError.kind === "cancelled") {
          setStatus({ kind: "info", message: "Test annulé." });
        } else if (appError.kind === "passwordRequired") {
          setStatus({
            kind: "error",
            message: `Test impossible — mot de passe requis : ${appError.message}`,
          });
          setPendingAction({ kind: "test", path });
        } else {
          setStatus({
            kind: "error",
            message: `Archive endommagée : ${appError.message}`,
          });
        }
      } finally {
        finishUiOperation(generation);
      }
    },
    [startUiOperation, finishUiOperation, isCurrentUiOperation],
  );

  // Découpe de l'archive ouverte en volumes (dest.001, .002, …).
  const handleSplit = useCallback(
    async (partSize: number) => {
      if (!archive || busyRef.current) return;
      if (isVolumePartName(archive.name)) {
        setStatus({
          kind: "error",
          message: "Une partie de volume ne peut pas être découpée une nouvelle fois.",
        });
        return;
      }
      const generation = startUiOperation("split");
      setSplitOpen(false);
      setStatus(null);
      try {
        const destBase = await save({
          title: "Nom de base des volumes",
          defaultPath: archive.path,
          filters: [],
        });
        if (!isCurrentUiOperation(generation)) return;
        if (typeof destBase !== "string" || destBase.length === 0) return;
        const normalizedBase = ensureVolumeBase(destBase, archive.name);
        if (!normalizedBase) {
          setStatus({
            kind: "error",
            message: "Choisissez une base sans suffixe .NNN et compatible avec le format de l'archive.",
          });
          return;
        }
        const id = beginOperation();
        const result = await splitArchive(
          id,
          archive.path,
          normalizedBase,
          partSize,
        );
        if (!isCurrentUiOperation(generation)) return;
        setLastResult(result);
        setStatus({
          kind: "success",
          message: `Archive découpée en ${result.files} volume(s) · ${formatBytes(result.bytes)} en ${formatDuration(result.elapsedMs)} → ${normalizedBase}.001`,
        });
      } catch (error) {
        if (!isCurrentUiOperation(generation)) return;
        const appError = asAppError(error);
        if (appError.kind === "cancelled") {
          setStatus({ kind: "info", message: "Découpe annulée." });
        } else {
          setStatus({
            kind: "error",
            message: `Échec de la découpe : ${appError.message}`,
          });
        }
      } finally {
        finishUiOperation(generation);
      }
    },
    [
      archive,
      startUiOperation,
      finishUiOperation,
      isCurrentUiOperation,
    ],
  );

  // Aperçu d'une entrée : lecture mémoire côté backend, aucun fichier écrit.
  const handlePreview = useCallback(
    async (entryPath: string, password: string | null) => {
      if (!archive || busyRef.current) return;
      const generation = startUiOperation("preview");
      setStatus(null);
      try {
        const payload = await previewEntry(archive.path, entryPath, password);
        if (!isCurrentUiOperation(generation)) return;
        setPreview({
          entryName: fileNameOf(entryPath),
          kind: payload.kind,
          mime: payload.mime,
          content: payload.content,
        });
      } catch (error) {
        if (!isCurrentUiOperation(generation)) return;
        const appError = asAppError(error);
        setStatus({
          kind: "error",
          message: `Aperçu impossible : ${appError.message}`,
        });
      } finally {
        finishUiOperation(generation);
      }
    },
    [
      archive,
      startUiOperation,
      finishUiOperation,
      isCurrentUiOperation,
    ],
  );

  // Somme SHA-256 de l'archive (volumes réassemblés au besoin).
  const handleChecksum = useCallback(async () => {
    if (!archive || busyRef.current) return;
    const generation = startUiOperation("checksum");
    setStatus(null);
    try {
      const result = await checksumArchive(archive.path);
      if (!isCurrentUiOperation(generation)) return;
      setStatus({
        kind: "success",
        message: `SHA-256 (${formatBytes(result.bytes)}) — ${result.fileName}`,
        checksum: result.checksum,
      });
    } catch (error) {
      if (!isCurrentUiOperation(generation)) return;
      const appError = asAppError(error);
      setStatus({
        kind: "error",
        message: `Échec du calcul : ${appError.message}`,
      });
    } finally {
      finishUiOperation(generation);
    }
  }, [
    archive,
    startUiOperation,
    finishUiOperation,
    isCurrentUiOperation,
  ]);

  // Export du fichier .sha256 à l'emplacement choisi.
  const handleExportChecksum = useCallback(async () => {
    if (!archive || !status?.checksum || busyRef.current) return;
    const generation = startUiOperation("export");
    const checksum = status.checksum;
    try {
      const dest = await save({
        title: "Exporter la somme SHA-256",
        defaultPath: `${archive.path}.sha256`,
        filters: [{ name: "Somme SHA-256", extensions: ["sha256"] }],
      });
      if (!isCurrentUiOperation(generation)) return;
      if (typeof dest !== "string" || dest.length === 0) return;
      const result = await exportChecksum(archive.path, dest);
      if (!isCurrentUiOperation(generation)) return;
      const changed = result.checksum !== checksum;
      setStatus({
        kind: changed ? "info" : "success",
        message: changed
          ? `Archive modifiée pendant l'export ; nouvelle somme SHA-256 exportée → ${dest}`
          : `Somme SHA-256 exportée → ${dest}`,
        // Toujours afficher le hash du fichier réellement écrit.
        checksum: result.checksum,
      });
    } catch (error) {
      if (!isCurrentUiOperation(generation)) return;
      const appError = asAppError(error);
      setStatus({
        kind: "error",
        message: `Échec de l'export : ${appError.message}`,
      });
    } finally {
      finishUiOperation(generation);
    }
  }, [
    archive,
    status,
    startUiOperation,
    finishUiOperation,
    isCurrentUiOperation,
  ]);

  const pickExtractDir = useCallback(
    async (password: string | null, selection: string[]) => {
      if (!archive || busyRef.current) return;
      const path = archive.path;
      const generation = startUiOperation("pick-extract");
      let destDir: string | null = null;
      try {
        const picked = await open({ directory: true, multiple: false });
        if (typeof picked === "string" && picked.length > 0) destDir = picked;
      } catch (error) {
        if (isCurrentUiOperation(generation)) {
          reportNativeError("Impossible de choisir la destination", error);
        }
      } finally {
        finishUiOperation(generation);
      }
      if (destDir && isCurrentUiOperation(generation)) {
        await handleExtract(destDir, password, selection, path);
      }
    },
    [
      archive,
      handleExtract,
      startUiOperation,
      finishUiOperation,
      isCurrentUiOperation,
      reportNativeError,
    ],
  );

  const pickCreateFiles = useCallback(async () => {
    if (busyRef.current) return;
    const generation = startUiOperation("pick-create");
    let picked: string[] | null = null;
    try {
      const result = await open({
        multiple: true,
        filters: [{ name: "Tous les fichiers", extensions: ["*"] }],
      });
      if (isCurrentUiOperation(generation) && Array.isArray(result)) {
        picked = result;
      }
    } catch (error) {
      if (isCurrentUiOperation(generation)) {
        reportNativeError("Impossible de choisir les sources", error);
      }
    } finally {
      finishUiOperation(generation);
    }
    if (!isCurrentUiOperation(generation) || !picked || picked.length === 0) return;
    setSources(picked);
    setCreating(true);
    // Nouvelle session de création : saisie et format réinitialisés.
    setCreateFormat("zip");
    setEncryptionEnabled(false);
    setCreatePassword("");
    setCreatePasswordConfirm("");
  }, [
    startUiOperation,
    finishUiOperation,
    isCurrentUiOperation,
    reportNativeError,
  ]);

  // Ajoute des sources supplémentaires (fichiers ou dossiers) à l'archive
  // en cours de création, sans doublons.
  const addCreateSources = useCallback(
    async (directory: boolean) => {
      if (busyRef.current) return;
      const generation = startUiOperation("pick-sources");
      let picked: string[] | null = null;
      try {
        const result = await open({
          multiple: true,
          directory,
          ...(directory
            ? {}
            : { filters: [{ name: "Tous les fichiers", extensions: ["*"] }] }),
        });
        if (isCurrentUiOperation(generation) && Array.isArray(result)) {
          picked = result;
        }
      } catch (error) {
        if (isCurrentUiOperation(generation)) {
          reportNativeError("Impossible d'ajouter les sources", error);
        }
      } finally {
        finishUiOperation(generation);
      }
      if (!isCurrentUiOperation(generation) || !picked || picked.length === 0) return;
      setSources((prev) => [...new Set([...prev, ...picked])]);
      setCreating(true);
    },
    [
      startUiOperation,
      finishUiOperation,
      isCurrentUiOperation,
      reportNativeError,
    ],
  );

  const retryWithPassword = useCallback(() => {
    const pending = pendingAction;
    if (!pending) return;
    const password = pendingPassword.length > 0 ? pendingPassword : null;
    switch (pending.kind) {
      case "extract":
        void handleExtract(
          pending.destDir,
          password,
          pending.selection,
          pending.path,
        );
        break;
      case "test":
        void handleTest(password, pending.path);
        break;
      case "open":
        void openArchive(pending.path, password);
        break;
    }
  }, [
    pendingAction,
    pendingPassword,
    openArchive,
    handleExtract,
    handleTest,
  ]);

  const pickSavePath = useCallback(
    async (sources: string[]) => {
      if (busyRef.current || sources.length === 0) return;
      // Le mot de passe est validé avant même le choix de l'emplacement.
      const password = effectiveCreatePassword(
        encryptionEnabled,
        createPassword,
        createPasswordConfirm,
      );
      if (encryptionEnabled && password === null) {
        setStatus({
          kind: "error",
          message: createPwdError ?? "Mot de passe invalide.",
        });
        return;
      }
      const format = createFormat;
      const filters =
        format === "sevenz"
          ? [{ name: "Archive 7z", extensions: ["7z"] }]
          : format === "targz"
            ? [{ name: "Archive TAR.GZ", extensions: ["gz", "tgz"] }]
            : format === "tarzst"
              ? [{ name: "Archive TAR.ZST", extensions: ["zst", "tzst"] }]
              : [{ name: "Archive ZIP", extensions: ["zip"] }];
      const generation = startUiOperation("pick-save");
      let dest: string | null = null;
      try {
        const picked = await save({ filters });
        if (isCurrentUiOperation(generation) && typeof picked === "string") {
          dest = picked;
        }
      } catch (error) {
        if (isCurrentUiOperation(generation)) {
          reportNativeError("Impossible de choisir la destination", error);
        }
      } finally {
        finishUiOperation(generation);
      }
      if (!dest || !isCurrentUiOperation(generation)) return;
      // Suffixe conforme au format : « x.gz » seul serait illisible à
      // l'ouverture (seuls tar.gz/tgz sont reconnus).
      const normalized = ensureCreateExtension(dest, format);
      await handleCreate(normalized, sources, password, format);
    },
    [
      handleCreate,
      createFormat,
      encryptionEnabled,
      createPassword,
      createPasswordConfirm,
      createPwdError,
      startUiOperation,
      finishUiOperation,
      isCurrentUiOperation,
      reportNativeError,
    ],
  );

  // Raccourcis clavier : Ctrl+O ouvrir, Ctrl+N nouvelle archive.
  useEffect(() => {
    const onKeyDown = (event: KeyboardEvent) => {
      if (
        document.querySelector(
          '[role="dialog"][aria-modal="true"], .password-prompt',
        )
      ) {
        return;
      }
      if (!event.ctrlKey || event.altKey || event.shiftKey) return;
      const key = event.key.toLowerCase();
      if (key === "o" && !busy) {
        event.preventDefault();
        void chooseArchive();
      } else if (key === "n" && !busy) {
        event.preventDefault();
        void pickCreateFiles();
      }
    };
    document.addEventListener("keydown", onKeyDown);
    return () => document.removeEventListener("keydown", onKeyDown);
  }, [busy, chooseArchive, pickCreateFiles]);

  // Easter egg : la séquence « JIMBO » (hors champ de saisie) déclenche
  // l'affichage du score Balatro de la dernière opération.
  useEffect(() => {
    let buffer = "";
    const onKeyDown = (event: KeyboardEvent) => {
      if (
        document.querySelector(
          '[role="dialog"][aria-modal="true"], .password-prompt',
        )
      ) {
        buffer = "";
        return;
      }
      const tag = document.activeElement?.tagName;
      if (
        event.key.length !== 1 ||
        event.ctrlKey ||
        event.altKey ||
        event.metaKey ||
        tag === "INPUT" ||
        tag === "TEXTAREA"
      ) {
        buffer = "";
        return;
      }
      buffer = (buffer + event.key.toLowerCase()).slice(-5);
      if (buffer === "jimbo") {
        buffer = "";
        setBalatroPraise(pickPraise());
        setShowBalatro(true);
        setBalatroMode((prev) => !prev);
      }
    };
    document.addEventListener("keydown", onKeyDown);
    return () => document.removeEventListener("keydown", onKeyDown);
  }, []);

  return (
    <div className="app">
      {busy && (
        <div
          className="busy-bar"
          role="progressbar"
          aria-label="Opération en cours"
          aria-valuemin={0}
          aria-valuemax={100}
          aria-valuenow={
            progress && progress.total > 0
              ? Math.min(100, (progress.done / progress.total) * 100)
              : undefined
          }
          aria-valuetext={
            progress && progress.total > 0
              ? `${Math.round((progress.done / progress.total) * 100)} %`
              : busyAction ?? "Opération en cours"
          }
        >
          {progress && progress.total > 0 ? (
            <div
              className="busy-fill"
              style={{
                width: `${Math.min(100, (progress.done / progress.total) * 100)}%`,
              }}
            />
          ) : (
            <div className="busy-sweep" />
          )}
        </div>
      )}
      {busy && cancellable && (
        <button
          className="cancel-button"
          onClick={() => void cancelCurrentOperation()}
          title="Annuler l'opération en cours"
        >
          ANNULER
        </button>
      )}
      <header className="header">
        <div className="brand">
          <LogoIcon className="brand-mark" />
          <h1>LibreRAR</h1>
        </div>
        <div className="header-actions">
          <button onClick={() => void chooseArchive()} disabled={busy}>
            Ouvrir une archive…
          </button>
          <button onClick={() => void pickCreateFiles()} disabled={busy}>
            Nouvelle archive…
          </button>
          {archive && (
            <button className="ghost" onClick={closeArchive} disabled={busy}>
              {confirmClose ? "Confirmer ?" : "Fermer"}
            </button>
          )}
          <button
            className="ghost"
            disabled={busy}
            onClick={() => {
              setSplitOpen(false);
              setPreview(null);
              setPendingAction(null);
              setPendingPassword("");
              setSettingsOpen(true);
            }}
            aria-haspopup="dialog"
            aria-expanded={settingsOpen}
            aria-label="Paramètres"
          >
            <SettingsIcon className="header-icon" />
          </button>
        </div>
      </header>

      {settingsOpen && (
        <SettingsPanel
          settings={settings}
          onChange={updateSettings}
          onClose={() => setSettingsOpen(false)}
        />
      )}

      {splitOpen && archive && (
        <SplitPanel
          archiveName={archive.name}
          onPick={(partSize) => void handleSplit(partSize)}
          onClose={() => setSplitOpen(false)}
        />
      )}

      {preview && (
        <PreviewModal preview={preview} onClose={() => setPreview(null)} />
      )}

      {status && (
        <div
          className={`status status-${status.kind}`}
          role={status.kind === "error" ? "alert" : "status"}
        >
          {(() => {
            const StatusIcon = STATUS_ICONS[status.kind];
            return <StatusIcon className="status-icon" />;
          })()}
          <span className="status-message">{status.message}</span>
          {status.kind === "success" && status.checksum && (
            <>
              <code className="status-hash">{status.checksum}</code>
              <button
                className="status-action"
                onClick={() => void copyText(status.checksum ?? "")}
              >
                Copier
              </button>
              <button
                className="status-action"
                disabled={busy}
                onClick={() => void handleExportChecksum()}
              >
                Exporter…
              </button>
            </>
          )}
          {status.kind === "success" && extractDest && (
            <button
              className="status-action"
              onClick={() => void revealFolder(extractDest)}
            >
              Ouvrir le dossier
            </button>
          )}
          <button
            className="status-close"
            onClick={() => setStatus(null)}
            aria-label="Fermer le message"
          >
            <XIcon />
          </button>
        </div>
      )}

      {pendingAction && (
        <PasswordPrompt
          path={pendingAction.path}
          action={pendingAction.kind}
          busy={busy}
          password={pendingPassword}
          onPasswordChange={setPendingPassword}
          onRetry={retryWithPassword}
          onCancel={() => {
            setPendingAction(null);
            setPendingPassword("");
          }}
        />
      )}

      <main className="main">
        {creating ? (
          <CreatePanel
            busy={busy}
            sources={sources}
            format={createFormat}
            encryptionEnabled={encryptionEnabled}
            password={createPassword}
            passwordConfirm={createPasswordConfirm}
            passwordError={createPwdError}
            onCancel={() => setCreating(false)}
            onCreate={() => void pickSavePath(sources)}
            onAddFiles={() => void addCreateSources(false)}
            onAddDir={() => void addCreateSources(true)}
            onFormatChange={changeCreateFormat}
            onToggleEncryption={setEncryptionEnabled}
            onPasswordChange={setCreatePassword}
            onPasswordConfirmChange={setCreatePasswordConfirm}
          />
        ) : archive ? (
          <ArchiveView
            key={`${archive.path}:${archiveRevision}`}
            archiveName={archive.name}
            format={archive.format}
            entries={archive.entries}
            busy={busy}
            busyAction={busyAction}
            canSplit={!isVolumePartName(archive.name)}
            onExtract={(password, selection) =>
              void pickExtractDir(password, selection)
            }
            onTest={(password) => void handleTest(password, archive.path)}
            onSplit={() => {
              setSettingsOpen(false);
              setPreview(null);
              setPendingAction(null);
              setPendingPassword("");
              setSplitOpen(true);
            }}
            onChecksum={() => void handleChecksum()}
            onPreview={(entryPath, password) =>
              void handlePreview(entryPath, password)
            }
          />
        ) : (
          <>
            <DropZone busy={busy} onPick={() => void chooseArchive()} />
            {history.length > 0 && (
              <section className="history-panel" aria-label="Archives récentes">
                <h2>Récentes</h2>
                <ul>
                  {history.map((recent) => (
                    <li key={recent.path}>
                      <button
                        className="history-item"
                        disabled={busy}
                        title={recent.path}
                        onClick={() => void openArchive(recent.path)}
                      >
                        {recent.name}
                      </button>
                    </li>
                  ))}
                </ul>
                <button
                  className="ghost"
                  onClick={() => {
                    if (clearHistory()) {
                      setHistory([]);
                    } else {
                      setStatus({
                        kind: "error",
                        message: "Impossible d'effacer l'historique localement.",
                      });
                    }
                  }}
                >
                  Effacer l'historique
                </button>
              </section>
            )}
          </>
        )}
      </main>

      <footer className="footer">
        <span>
          LibreRAR — gestionnaire d'archives libre · RAR (lecture), ZIP, 7z,
          TAR, volumes
        </span>
        <span className="footer-shortcuts">
          <kbd>Ctrl+O</kbd> Ouvrir
          <kbd>Ctrl+N</kbd> Nouvelle
          <kbd>/</kbd> Filtrer
        </span>
      </footer>

      {showBalatro && (
        <BalatroPopup
          praise={balatroPraise}
          caption={
            balatroMode
              ? "MODE BALATRO ACTIF — RETAPEZ JIMBO POUR SORTIR"
              : "MODE BALATRO DÉSACTIVÉ"
          }
          chips={lastResult ? formatBytes(lastResult.bytes) : "LIBRE"}
          mult={lastResult ? `${lastResult.files}` : "RAR"}
          onDone={() => setShowBalatro(false)}
        />
      )}
    </div>
  );
}
