use std::{
    collections::{HashMap, HashSet},
    fs::{self, File},
    io::{self, Read, Write},
    path::{Component, Path, PathBuf},
    sync::{
        atomic::{AtomicBool, AtomicUsize, Ordering},
        mpsc, Arc, Mutex,
    },
    thread,
};

use base64::Engine as _;
use serde::Serialize;
use tauri::{AppHandle, Emitter};
use zip::{
    result::ZipError, write::SimpleFileOptions, AesMode, CompressionMethod, ZipArchive, ZipWriter,
};

/// Adaptateur limité aux noms utilisés par LibreRAR pour migrer vers le fork
/// maintenu de sevenz-rust2, sans changer la logique métier.
mod sevenz_rust {
    pub use sevenz_rust2::encoder_options::AesEncoderOptions;
    #[cfg(test)]
    pub use sevenz_rust2::{compress_to_path, compress_to_path_encrypted};
    pub use sevenz_rust2::{
        ArchiveEntry as SevenZArchiveEntry, ArchiveReader as SevenZReader,
        ArchiveWriter as SevenZWriter, EncoderMethod as SevenZMethod, EntryDecision, Error,
        Password,
    };
}

/// Options d'écriture d'une entrée ZIP. Le paramètre de durée de vie porte
/// l'emprunt du mot de passe AES (`with_aes_encryption` emprunte la
/// chaîne) ; sans mot de passe, l'alias dégénère en `SimpleFileOptions`.
type EntryOptions<'p> = zip::write::FileOptions<'p, 'static, ()>;

#[derive(Serialize)]
#[serde(rename_all = "camelCase")]
pub struct ArchiveEntry {
    pub path: String,
    pub size: u64,
    pub compressed_size: u64,
    pub is_dir: bool,
    /// `Some(true/false)` : le caractère chiffré est connu (ZIP, TAR) ;
    /// absent : inconnu (RAR, 7z) — l'UI garde alors le champ mot de passe.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub encrypted: Option<bool>,
}

#[derive(Debug, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct OperationResult {
    pub files: u64,
    pub bytes: u64,
    /// Durée de l'opération (annulation et nettoyage exclus).
    pub elapsed_ms: u64,
}

/// Erreur d'une commande IPC, sérialisée vers le frontend sous la forme
/// `{ kind, message }`. `kind` permet à l'UI de distinguer un mot de passe
/// manquant ou une annulation d'un échec générique.
#[derive(Debug, Serialize)]
#[serde(tag = "kind", rename_all = "camelCase")]
enum CommandError {
    Cancelled { message: String },
    PasswordRequired { message: String },
    Failed { message: String },
}

const OP_CANCELLED: &str = "Opération annulée.";
const OP_PASSWORD: &str = "Mot de passe requis ou incorrect.";

impl CommandError {
    fn cancelled() -> Self {
        Self::Cancelled {
            message: OP_CANCELLED.into(),
        }
    }

    fn password_required() -> Self {
        Self::PasswordRequired {
            message: OP_PASSWORD.into(),
        }
    }

    fn failed<E: std::fmt::Display>(e: E) -> Self {
        Self::Failed {
            message: e.to_string(),
        }
    }
}

impl std::fmt::Display for CommandError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        let message = match self {
            Self::Cancelled { message }
            | Self::PasswordRequired { message }
            | Self::Failed { message } => message,
        };
        f.write_str(message)
    }
}

/// Traduit une erreur du crate `zip` (mot de passe incorrect = typé).
fn zip_err(error: ZipError) -> CommandError {
    match error {
        ZipError::InvalidPassword => CommandError::password_required(),
        other => CommandError::failed(other),
    }
}

/// Traduit une erreur du crate `unrar` (codes ERAR_MISSING_PASSWORD et
/// ERAR_BAD_PASSWORD = mot de passe requis/incorrect).
fn rar_err(error: unrar::error::UnrarError) -> CommandError {
    use unrar::error::Code;
    match error.code {
        Code::MissingPassword | Code::BadPassword => CommandError::password_required(),
        _ => CommandError::failed(error),
    }
}

fn rar_context_err(ctx: Option<&OpContext>, error: unrar::error::UnrarError) -> CommandError {
    match ctx {
        Some(ctx) => prefer_cancellation(ctx, rar_err(error)),
        None => rar_err(error),
    }
}

/// Traduit une erreur du crate `sevenz-rust2` (chiffrage = mot de passe).
fn sevenz_err(error: sevenz_rust::Error) -> CommandError {
    match error {
        sevenz_rust::Error::PasswordRequired | sevenz_rust::Error::MaybeBadPassword(_) => {
            CommandError::password_required()
        }
        other => CommandError::failed(other),
    }
}

/// Recherche une erreur 7z dans la chaîne `io::Error`, y compris dans les
/// erreurs imbriquées produites par les décodeurs.
fn sevenz_error_matches(error: &io::Error, predicate: fn(&sevenz_rust::Error) -> bool) -> bool {
    let Some(inner) = error
        .get_ref()
        .and_then(|error| error.downcast_ref::<sevenz_rust::Error>())
    else {
        return false;
    };
    if predicate(inner) {
        return true;
    }
    match inner {
        sevenz_rust::Error::Io(source, _) | sevenz_rust::Error::MaybeBadPassword(source) => {
            sevenz_error_matches(source, predicate)
        }
        _ => false,
    }
}

fn is_sevenz_password_error(error: &sevenz_rust::Error) -> bool {
    matches!(
        error,
        sevenz_rust::Error::PasswordRequired | sevenz_rust::Error::MaybeBadPassword(_)
    )
}

fn is_sevenz_resource_error(error: &sevenz_rust::Error) -> bool {
    matches!(
        error,
        sevenz_rust::Error::MaxMemLimited { .. } | sevenz_rust::Error::Unsupported(_)
    )
}

fn is_sevenz_non_password_error(error: &sevenz_rust::Error) -> bool {
    !matches!(
        error,
        sevenz_rust::Error::PasswordRequired
            | sevenz_rust::Error::MaybeBadPassword(_)
            | sevenz_rust::Error::MaxMemLimited { .. }
            | sevenz_rust::Error::Unsupported(_)
            | sevenz_rust::Error::Io(_, _)
    )
}

fn command_io_error(error: io::Error) -> CommandError {
    if sevenz_error_matches(&error, is_sevenz_password_error) {
        CommandError::password_required()
    } else {
        CommandError::failed(error)
    }
}

/// Les décodeurs 7z signalent un mauvais mot de passe par une erreur I/O.
/// Les erreurs natives de format/CRC sont conservées : avec un mot de passe
/// correct, une charge utile corrompue ne doit pas rouvrir le prompt. Seules
/// les erreurs de décodage ambiguës `InvalidData` ou `UnexpectedEof` peuvent
/// encore suggérer un mot de passe incorrect.
fn sevenz_read_error(error: io::Error, password_provided: bool) -> CommandError {
    if sevenz_error_matches(&error, is_sevenz_resource_error)
        || sevenz_error_matches(&error, is_sevenz_non_password_error)
    {
        return CommandError::failed(error);
    }
    if password_provided
        && matches!(
            error.kind(),
            io::ErrorKind::InvalidData | io::ErrorKind::UnexpectedEof
        )
    {
        CommandError::password_required()
    } else {
        command_io_error(error)
    }
}

type CommandResult<T> = Result<T, CommandError>;

/// Progression d'une opération, émise vers le frontend (événement
/// `operation-progress`).
#[derive(Clone, Serialize)]
#[serde(rename_all = "camelCase")]
struct ProgressPayload {
    id: String,
    done: u64,
    total: u64,
    current: String,
}

/// Opérations en cours : identifiants actifs (`running`) et demandes
/// d'annulation (`cancelled`). `end` retire le jeton, ce qui garantit
/// qu'aucun jeton orphelin ne subsiste après une annulation tardive.
const MAX_EXTRACTION_ENTRIES: u64 = 100_000;

fn entry_limit_error() -> CommandError {
    CommandError::failed(format!(
        "Trop d'entrées à extraire (maximum {MAX_EXTRACTION_ENTRIES})."
    ))
}

#[derive(Default)]
struct OperationRegistry {
    running: Mutex<HashSet<String>>,
    cancelled: Mutex<HashSet<String>>,
    /// Budget d'octets restant pour les extractions, indexé par opération.
    budgets: Mutex<HashMap<String, u64>>,
    /// Nombre d'entrées déjà parcourues dans une extraction.
    entries: Mutex<HashMap<String, u64>>,
}

impl OperationRegistry {
    fn begin(&self, id: &str) -> CommandResult<()> {
        // Les deux ensembles sont mis à jour sous le verrou `running` :
        // une annulation ne peut donc pas être effacée entre l insertion et
        // la remise à zéro du jeton.
        let mut running = self.running.lock().unwrap();
        if !running.insert(id.to_string()) {
            return Err(CommandError::failed(
                "Une opération avec cet identifiant est déjà active.",
            ));
        }
        self.cancelled.lock().unwrap().remove(id);
        self.budgets.lock().unwrap().remove(id);
        self.entries.lock().unwrap().remove(id);
        Ok(())
    }

    fn end(&self, id: &str) {
        // Verrouiller `running` pendant les deux retraits empêche aussi une
        // annulation d'insérer un jeton juste après la fin de l'opération.
        let mut running = self.running.lock().unwrap();
        running.remove(id);
        self.cancelled.lock().unwrap().remove(id);
        self.budgets.lock().unwrap().remove(id);
        self.entries.lock().unwrap().remove(id);
    }

    /// Demande l'annulation de l'opération `id` ; sans effet si elle n'est
    /// plus en cours (évite de laisser des jetons orphelins).
    fn cancel(&self, id: &str) {
        let running = self.running.lock().unwrap();
        if running.contains(id) {
            self.cancelled.lock().unwrap().insert(id.to_string());
        }
    }

    fn is_cancelled(&self, id: &str) -> bool {
        self.cancelled.lock().unwrap().contains(id)
    }

    /// Compte une entrée d'extraction et refuse les archives trop nombreuses.
    fn count_entry(&self, id: &str) -> CommandResult<()> {
        let mut entries = self.entries.lock().unwrap();
        let count = entries.entry(id.to_string()).or_insert(0);
        if *count >= MAX_EXTRACTION_ENTRIES {
            return Err(entry_limit_error());
        }
        *count += 1;
        Ok(())
    }

    /// Fixe le budget d'une extraction sans écraser une valeur de test plus
    /// petite déjà installée.
    fn set_budget(&self, id: &str, bytes: u64) {
        self.budgets
            .lock()
            .unwrap()
            .entry(id.to_string())
            .or_insert(bytes);
    }

    /// Vérifie qu'un volume déclaré tient dans le budget sans le consommer.
    fn ensure_budget(&self, id: &str, amount: u64) -> CommandResult<()> {
        let budgets = self.budgets.lock().unwrap();
        if let Some(remaining) = budgets.get(id) {
            if amount > *remaining {
                return Err(CommandError::failed(format!(
                    "Espace disque insuffisant pour l'extraction : {} octet(s) restant(s).",
                    *remaining
                )));
            }
        }
        Ok(())
    }

    /// Consomme atomiquement des octets du budget. Les opérations sans budget
    /// (listing, test, création) ne sont pas affectées.
    fn consume_budget(&self, id: &str, amount: u64) -> CommandResult<()> {
        let mut budgets = self.budgets.lock().unwrap();
        if let Some(remaining) = budgets.get_mut(id) {
            if amount > *remaining {
                return Err(CommandError::failed(format!(
                    "Espace disque insuffisant pour l'extraction : {} octet(s) restant(s).",
                    *remaining
                )));
            }
            *remaining -= amount;
        }
        Ok(())
    }
}

/// Contexte d'opération : vérifie l'annulation, émet la progression.
/// `app`/`registry` sont absents dans les tests unitaires (tout devient no-op).
struct OpContext<'a> {
    app: Option<&'a AppHandle>,
    registry: Option<&'a OperationRegistry>,
    id: &'a str,
}

impl OpContext<'_> {
    /// Erre si l'utilisateur a demandé l'annulation de l'opération.
    fn check(&self) -> CommandResult<()> {
        match self.registry {
            Some(registry) if registry.is_cancelled(self.id) => Err(CommandError::cancelled()),
            _ => Ok(()),
        }
    }

    fn consume(&self, amount: u64) -> CommandResult<()> {
        match self.registry {
            Some(registry) => registry.consume_budget(self.id, amount),
            None => Ok(()),
        }
    }

    fn entry(&self) -> CommandResult<()> {
        match self.registry {
            Some(registry) => registry.count_entry(self.id),
            None => Ok(()),
        }
    }

    /// Borne les archives dont le total est connu avant le parcours.
    fn entry_total(&self, total: u64) -> CommandResult<()> {
        if self.registry.is_some() && total > MAX_EXTRACTION_ENTRIES {
            Err(entry_limit_error())
        } else {
            Ok(())
        }
    }

    fn ensure(&self, amount: u64) -> CommandResult<()> {
        match self.registry {
            Some(registry) => registry.ensure_budget(self.id, amount),
            None => Ok(()),
        }
    }

    fn progress(&self, done: u64, total: u64, current: &str) {
        if let Some(app) = self.app {
            let _ = app.emit(
                "operation-progress",
                ProgressPayload {
                    id: self.id.to_string(),
                    done,
                    total,
                    current: current.to_string(),
                },
            );
        }
    }
}

/// Adaptateur d'I/O qui observe l'annulation avant et après chaque opération.
/// Les crates `sevenz-rust2` et `tar` effectuent elles-mêmes de nombreuses
/// lectures/écritures dans un seul appel ; cet adaptateur réduit la fenêtre où
/// une demande d'annulation resterait invisible jusqu'à la prochaine entrée.
struct CancellableIo<'a, 'b, R> {
    inner: R,
    ctx: &'a OpContext<'b>,
}

impl<'a, 'b, R> CancellableIo<'a, 'b, R> {
    fn new(inner: R, ctx: &'a OpContext<'b>) -> Self {
        Self { inner, ctx }
    }

    fn check(&self) -> io::Result<()> {
        self.ctx.check().map_err(|_| {
            // `Interrupted` serait réessayé par `write_all`/`read_to_end` :
            // avec un jeton toujours annulé, cela provoquerait une boucle.
            io::Error::other(OP_CANCELLED)
        })
    }

    /// Conserve l'erreur filesystem si elle existe, mais donne la priorité à
    /// une annulation demandée pendant l'opération native.
    fn finish<T>(&self, result: io::Result<T>) -> io::Result<T> {
        self.check()?;
        result
    }
}

impl<R: Read> Read for CancellableIo<'_, '_, R> {
    fn read(&mut self, buffer: &mut [u8]) -> io::Result<usize> {
        self.check()?;
        let result = self.inner.read(buffer);
        self.finish(result)
    }
}

impl<R: Write> Write for CancellableIo<'_, '_, R> {
    fn write(&mut self, buffer: &[u8]) -> io::Result<usize> {
        self.check()?;
        let result = self.inner.write(buffer);
        self.finish(result)
    }

    fn flush(&mut self) -> io::Result<()> {
        self.check()?;
        let result = self.inner.flush();
        self.finish(result)
    }
}

impl<R: io::Seek> io::Seek for CancellableIo<'_, '_, R> {
    fn seek(&mut self, position: io::SeekFrom) -> io::Result<u64> {
        self.check()?;
        let result = self.inner.seek(position);
        self.finish(result)
    }
}

/// Une erreur native peut masquer une annulation demandée pendant l'appel.
/// Le registre reste la source de vérité pour conserver le type `Cancelled`.
fn prefer_cancellation(ctx: &OpContext, error: CommandError) -> CommandError {
    if ctx.check().is_err() {
        CommandError::cancelled()
    } else {
        error
    }
}

/// Copie un flux en vérifiant l'annulation avant chaque bloc et après le
/// dernier bloc. Le tampon borné évite de charger une entrée entière en mémoire.
fn copy_with_cancellation(
    ctx: &OpContext,
    reader: &mut dyn Read,
    writer: &mut dyn Write,
) -> CommandResult<u64> {
    copy_with_cancellation_impl(ctx, reader, writer, true)
}

/// Vidange un flux sans consommer le budget disque de l'extraction.
fn copy_with_cancellation_unbudgeted(
    ctx: &OpContext,
    reader: &mut dyn Read,
    writer: &mut dyn Write,
) -> CommandResult<u64> {
    copy_with_cancellation_impl(ctx, reader, writer, false)
}

fn copy_with_cancellation_impl(
    ctx: &OpContext,
    reader: &mut dyn Read,
    writer: &mut dyn Write,
    consume_budget: bool,
) -> CommandResult<u64> {
    copy_with_cancellation_impl_map(ctx, reader, writer, consume_budget, command_io_error)
}

fn copy_sevenz_with_cancellation(
    ctx: &OpContext,
    reader: &mut dyn Read,
    writer: &mut dyn Write,
    password_provided: bool,
    consume_budget: bool,
) -> CommandResult<u64> {
    copy_with_cancellation_impl_map(ctx, reader, writer, consume_budget, |error| {
        sevenz_read_error(error, password_provided)
    })
}

fn copy_with_cancellation_impl_map(
    ctx: &OpContext,
    reader: &mut dyn Read,
    writer: &mut dyn Write,
    consume_budget: bool,
    map_reader_error: impl Fn(io::Error) -> CommandError,
) -> CommandResult<u64> {
    let mut buffer = vec![0u8; 128 * 1024];
    let mut total = 0u64;
    loop {
        ctx.check()?;
        let read = reader
            .read(&mut buffer)
            .map_err(|error| prefer_cancellation(ctx, map_reader_error(error)))?;
        if read == 0 {
            break;
        }
        if consume_budget {
            ctx.consume(read as u64)?;
        }
        writer
            .write_all(&buffer[..read])
            .map_err(|error| prefer_cancellation(ctx, command_io_error(error)))?;
        total += read as u64;
    }
    ctx.check()?;
    Ok(total)
}

/// Transaction d'écriture des entrées extraites. Les fichiers temporaires
/// sont nettoyés automatiquement et les originaux remplacés sont restaurés
/// si l'opération globale échoue.
static TEMP_FILE_COUNTER: AtomicUsize = AtomicUsize::new(0);

/// Chemin temporaire ou de sauvegarde dans le dossier de destination. Le
/// compteur évite les collisions entre les fichiers d'une même opération.
fn temporary_sibling(path: &Path, kind: &str) -> PathBuf {
    let id = TEMP_FILE_COUNTER.fetch_add(1, Ordering::Relaxed);
    let name = match path.file_name() {
        Some(name) => name.to_string_lossy().into_owned(),
        None => "entree".to_string(),
    };
    path.with_file_name(format!(
        "{name}.librerar-{kind}-{}-{id}",
        std::process::id()
    ))
}

/// Nettoie un temporaire non encore renommé, y compris après une erreur de
/// copie ou d'extraction.
struct TempPathGuard(PathBuf);

impl TempPathGuard {
    fn new(dest: &Path, kind: &str) -> Self {
        Self(temporary_sibling(dest, kind))
    }

    fn path(&self) -> &Path {
        &self.0
    }
}

impl Drop for TempPathGuard {
    fn drop(&mut self) {
        let _ = fs::remove_file(&self.0);
    }
}

/// Une action à annuler si l'extraction globale échoue. Les actions sont
/// rejouées en ordre inverse pour gérer aussi les doublons de chemins.
enum ExtractedUndo {
    Created(PathBuf),
    CreatedDir(PathBuf),
    Replaced { dest: PathBuf, backup: PathBuf },
}

/// Transaction d'extraction : les nouveaux fichiers sont supprimés en cas
/// d'échec et les originaux remplacés sont restaurés depuis leur sauvegarde.
#[derive(Default)]
struct ExtractedFiles {
    undo: Vec<ExtractedUndo>,
    seen: HashSet<String>,
}

impl ExtractedFiles {
    fn register(&mut self, name: &str) -> CommandResult<()> {
        if !self.seen.insert(entry_key(name)) {
            return Err(CommandError::failed(format!(
                "Chemin d'entrée dupliqué ou ambigu : {name}"
            )));
        }
        Ok(())
    }

    fn track_created(&mut self, path: &Path) {
        self.undo.push(ExtractedUndo::Created(path.to_path_buf()));
    }

    fn track_created_dir(&mut self, path: &Path) {
        self.undo
            .push(ExtractedUndo::CreatedDir(path.to_path_buf()));
    }

    fn track_replaced(&mut self, dest: &Path, backup: PathBuf) {
        self.undo.push(ExtractedUndo::Replaced {
            dest: dest.to_path_buf(),
            backup,
        });
    }

    fn clean(&self) {
        for undo in self.undo.iter().rev() {
            match undo {
                ExtractedUndo::Created(path) => {
                    let _ = fs::remove_file(path);
                }
                ExtractedUndo::CreatedDir(path) => {
                    // remove_dir ne supprime que les dossiers vides : un
                    // fichier inattendu ou préexistant n'est jamais effacé.
                    let _ = fs::remove_dir(path);
                }
                ExtractedUndo::Replaced { dest, backup } => {
                    let _ = fs::remove_file(dest);
                    let _ = fs::rename(backup, dest);
                }
            }
        }
    }

    /// Une extraction réussie peut supprimer les sauvegardes ; en cas
    /// d'échec `clean` les utilise au contraire pour restaurer l'original.
    fn finish(&self) {
        for undo in &self.undo {
            if let ExtractedUndo::Replaced { backup, .. } = undo {
                let _ = fs::remove_file(backup);
            }
        }
    }
}

/// Crée les dossiers manquants en les enregistrant dans la transaction.
/// La récursion s'arrête au premier dossier existant et refuse les liens ou
/// fichiers utilisés comme parents.
fn create_dir_all_tracked(path: &Path, written: &mut ExtractedFiles) -> CommandResult<()> {
    if path.as_os_str().is_empty() {
        return Ok(());
    }
    match fs::symlink_metadata(path) {
        Ok(metadata) => {
            if metadata.file_type().is_symlink() || !metadata.is_dir() {
                return Err(CommandError::failed(format!(
                    "Parent de destination non régulier : {}",
                    path.display()
                )));
            }
            return Ok(());
        }
        Err(error) if error.kind() == io::ErrorKind::NotFound => {}
        Err(error) => return Err(CommandError::failed(error)),
    }
    if let Some(parent) = path.parent() {
        if parent != path {
            create_dir_all_tracked(parent, written)?;
        }
    }
    fs::create_dir(path).map_err(CommandError::failed)?;
    written.track_created_dir(path);
    Ok(())
}

/// Vérifie qu'un temporaire est bien un fichier régulier, pas un lien ou un
/// dossier créé par un extracteur natif.
fn ensure_regular_file(path: &Path) -> CommandResult<()> {
    let metadata = fs::symlink_metadata(path).map_err(CommandError::failed)?;
    if metadata.file_type().is_symlink() || !metadata.is_file() {
        return Err(CommandError::failed(format!(
            "Fichier temporaire non régulier refusé : {}",
            path.display()
        )));
    }
    Ok(())
}

/// Renomme un fichier temporaire à sa destination. Si la destination existe,
/// l'original est d'abord déplacé vers une sauvegarde suivie par la transaction.
fn commit_extracted_file(
    dest: &Path,
    temp: &Path,
    written: &mut ExtractedFiles,
) -> CommandResult<()> {
    ensure_regular_file(temp)?;
    if dest.is_dir() {
        return Err(CommandError::failed(format!(
            "La destination est un dossier : {}",
            dest.display()
        )));
    }

    let mut backup = None;
    match fs::symlink_metadata(dest) {
        Ok(_) => {
            let backup_path = temporary_sibling(dest, "backup");
            fs::rename(dest, &backup_path).map_err(CommandError::failed)?;
            written.track_replaced(dest, backup_path.clone());
            backup = Some(backup_path);
        }
        Err(error) if error.kind() == io::ErrorKind::NotFound => {}
        Err(error) => return Err(CommandError::failed(error)),
    }

    match fs::rename(temp, dest) {
        Ok(()) => {
            if backup.is_none() {
                written.track_created(dest);
            }
            Ok(())
        }
        Err(error) => {
            if let Some(backup_path) = backup {
                let _ = fs::remove_file(dest);
                if fs::rename(&backup_path, dest).is_ok() {
                    // La restauration a réussi : cette action ne doit plus être
                    // rejouée par le nettoyage global.
                    written.undo.pop();
                }
            }
            Err(CommandError::failed(error))
        }
    }
}

fn normalize_password(password: &Option<String>) -> CommandResult<Option<&str>> {
    match password.as_deref() {
        Some(p) if p.contains('\0') => Err(CommandError::failed(
            "Mot de passe invalide : octet NUL refusé.",
        )),
        Some(p) if !p.trim().is_empty() => Ok(Some(p)),
        _ => Ok(None),
    }
}

/// Valide un chemin filesystem natif fourni par le frontend. Les dialogues
/// Tauri renvoient des chemins absolus ; `..` et NUL sont refusés avant tout
/// accès. Les préfixes Windows sont admis uniquement sur Windows, où ils sont
/// nécessaires aux chemins natifs.
fn native_path(value: impl AsRef<str>) -> CommandResult<PathBuf> {
    let value = value.as_ref();
    if value.is_empty() || value.contains('\0') {
        return Err(CommandError::failed("Chemin natif invalide."));
    }
    let path = PathBuf::from(value);
    if !path.is_absolute() {
        return Err(CommandError::failed(format!(
            "Chemin natif absolu requis : {}",
            path.display()
        )));
    }
    if path
        .components()
        .any(|component| matches!(component, Component::ParentDir))
    {
        return Err(CommandError::failed(format!(
            "Composant .. refusé dans un chemin natif : {}",
            path.display()
        )));
    }
    #[cfg(windows)]
    for component in path.components() {
        if let Component::Normal(name) = component {
            validate_windows_component(&name.to_string_lossy(), value)?;
        }
    }
    Ok(path)
}

/// Canonicalise un dossier de destination existant et vérifie qu'il est bien
/// un dossier. Cela fige la racine utilisée pendant l'extraction.
fn native_directory(value: impl AsRef<str>) -> CommandResult<PathBuf> {
    let path = native_path(value)?;
    let canonical = fs::canonicalize(&path).map_err(CommandError::failed)?;
    if !canonical.is_dir() {
        return Err(CommandError::failed(format!(
            "Dossier de destination introuvable : {}",
            path.display()
        )));
    }
    Ok(canonical)
}

/// Canonicalise le parent d'une destination à créer, puis réattache son nom
/// de fichier. La création exclusive reste nécessaire pour la course finale.
fn native_destination(value: impl AsRef<str>) -> CommandResult<PathBuf> {
    let path = native_path(value)?;
    let parent = path
        .parent()
        .ok_or_else(|| CommandError::failed("Destination native invalide."))?;
    let file_name = path
        .file_name()
        .ok_or_else(|| CommandError::failed("Destination native invalide."))?;
    let parent = fs::canonicalize(parent).map_err(CommandError::failed)?;
    if !parent.is_dir() {
        return Err(CommandError::failed("Parent de destination invalide."));
    }
    Ok(parent.join(file_name))
}

/// Espace disponible pour l'utilisateur sur le volume de la destination.
#[cfg(unix)]
fn available_space(path: &Path) -> CommandResult<u64> {
    let stat = rustix::fs::statvfs(path).map_err(CommandError::failed)?;
    let block_size = if stat.f_frsize == 0 {
        stat.f_bsize
    } else {
        stat.f_frsize
    };
    Ok(stat.f_bavail.saturating_mul(block_size))
}

/// Equivalent Windows de `statvfs`, sans dépendance supplémentaire.
#[cfg(windows)]
fn available_space(path: &Path) -> CommandResult<u64> {
    use std::os::windows::ffi::OsStrExt;
    use windows_sys::Win32::Storage::FileSystem::GetDiskFreeSpaceExW;

    let wide: Vec<u16> = path
        .as_os_str()
        .encode_wide()
        .chain(std::iter::once(0))
        .collect();
    let mut available = 0u64;
    let result = unsafe {
        GetDiskFreeSpaceExW(
            wide.as_ptr(),
            &mut available,
            std::ptr::null_mut(),
            std::ptr::null_mut(),
        )
    };
    if result == 0 {
        Err(CommandError::failed(io::Error::last_os_error()))
    } else {
        Ok(available)
    }
}

#[cfg(not(any(unix, windows)))]
fn available_space(_path: &Path) -> CommandResult<u64> {
    // Plateformes de bureau non ciblées : pas de budget OS disponible.
    Ok(u64::MAX)
}

/// Valide un nom d'entrée d'archive sans le convertir en chemin natif.
fn validate_entry_name(name: &str) -> CommandResult<()> {
    safe_join(Path::new(""), name).map(|_| ())
}

/// Refuse toute entrée existante à la destination, y compris un lien
/// symbolique cassé que `Path::exists` ne détecte pas.
fn ensure_destination_absent(path: &Path) -> CommandResult<()> {
    match fs::symlink_metadata(path) {
        Ok(_) => Err(CommandError::failed(format!(
            "La destination existe déjà : {}",
            path.display()
        ))),
        Err(error) if error.kind() == io::ErrorKind::NotFound => Ok(()),
        Err(error) => Err(CommandError::failed(error)),
    }
}

/// Crée un fichier sans jamais le remplacer. `create_new` fournit la
/// garantie atomique face à une destination apparue après la première
/// vérification.
fn create_new_file(path: &Path) -> CommandResult<File> {
    ensure_destination_absent(path)?;
    fs::OpenOptions::new()
        .write(true)
        .create_new(true)
        .open(path)
        .map_err(CommandError::failed)
}

/// Écrit un nouveau fichier texte et supprime le fichier créé si l'écriture
/// ou le flush échoue.
fn write_new_file(path: &Path, contents: &str) -> CommandResult<()> {
    let mut file = create_new_file(path)?;
    let result = file
        .write_all(contents.as_bytes())
        .and_then(|_| file.flush())
        .map_err(CommandError::failed);
    if result.is_err() {
        drop(file);
        let _ = fs::remove_file(path);
    }
    result
}

/// Une entrée fait partie de la sélection si :
/// - elle est désignée nom pour nom ;
/// - elle se trouve dans un dossier sélectionné (le contenu d'un dossier
///   sélectionné est extrait) — seules les sélections de dossier (slash
///   final, garanti par le listing) rattachent un contenu, sinon un
///   fichier « notes » sélectionné capterait « notes/a.txt » ;
/// - c'est un dossier dont la sélection contient un descendant (le dossier
///   parent est alors créé pour son contenu).
///
/// Chaque rattachement exige un séparateur `/` pour éviter les collisions
/// (`sources` vs `sources2/x`, `notes` vs `notes.txt`).
fn is_selected(name: &str, is_dir: bool, selection: &HashSet<String>) -> bool {
    if selection.contains(name) {
        return true;
    }
    for selected in selection {
        // Entrée située dans un dossier sélectionné.
        if selected.ends_with('/') {
            if let Some(rest) = name.strip_prefix(selected.trim_end_matches('/')) {
                if rest.is_empty() {
                    if is_dir {
                        return true;
                    }
                } else if rest.starts_with('/') {
                    return true;
                }
            }
        }
        // Dossier parent d'un élément sélectionné.
        if is_dir {
            let dir = name.trim_end_matches('/');
            if selected
                .strip_prefix(dir)
                .is_some_and(|rest| rest.starts_with('/'))
            {
                return true;
            }
        }
    }
    false
}

/// Variante TAR détectée par le nom de fichier (`.tar`, `.tar.gz`, `.tgz`,
/// `.tar.xz`, `.txz`, `.tar.zst`, `.tzst`).
fn tar_variant(file_name: &str) -> Option<&'static str> {
    let lower = file_name.to_ascii_lowercase();
    if lower.ends_with(".tar") {
        Some("tar")
    } else if lower.ends_with(".tar.gz") || lower.ends_with(".tgz") {
        Some("targz")
    } else if lower.ends_with(".tar.xz") || lower.ends_with(".txz") {
        Some("tarxz")
    } else if lower.ends_with(".tar.zst") || lower.ends_with(".tzst") {
        Some("tarzst")
    } else {
        None
    }
}

fn detect_format(path: &Path) -> CommandResult<&'static str> {
    let name = path
        .file_name()
        .and_then(|n| n.to_str())
        .unwrap_or_default();
    if let Some(variant) = tar_variant(name) {
        return Ok(variant);
    }
    match path
        .extension()
        .and_then(|e| e.to_str())
        .map(|e| e.to_ascii_lowercase())
        .as_deref()
    {
        Some("zip" | "jar") => Ok("zip"),
        Some("rar") => Ok("rar"),
        Some("7z") => Ok("sevenz"),
        _ => Err(CommandError::failed(
            "Format non pris en charge (formats acceptés : zip, rar, 7z, tar, tar.gz, tar.xz, tar.zst)",
        )),
    }
}

/// Refuse les composants ambigus pour Windows, même quand le test est exécuté
/// sous Unix : flux alternatifs, caractères de contrôle, noms de périphériques
/// et points/espaces finaux que Windows normalise silencieusement.
fn validate_windows_component(component: &str, entry_name: &str) -> CommandResult<()> {
    if component.is_empty() || component == "." {
        return Ok(());
    }
    let invalid = component
        .chars()
        .any(|character| character == ':' || (character as u32) < 32);
    let trimmed = component.trim_end_matches([' ', '.']);
    let base = trimmed
        .split('.')
        .next()
        .unwrap_or_default()
        .to_ascii_uppercase();
    let reserved = matches!(base.as_str(), "CON" | "PRN" | "AUX" | "NUL")
        || (base.len() == 4
            && (base.starts_with("COM") || base.starts_with("LPT"))
            && matches!(base.as_bytes()[3], b'1'..=b'9'));
    if invalid
        || reserved
        || trimmed.is_empty()
        || component.ends_with(' ')
        || component.ends_with('.')
    {
        return Err(CommandError::failed(format!(
            "Composant Windows ambigu refusé : {entry_name}"
        )));
    }
    Ok(())
}

/// Joint `root` et `entry_name` en refusant tout chemin qui s'échapperait
/// de `root` (protection « zip-slip » : `..`, chemins absolus, préfixes
/// Windows, noms vides et octets nuls).
fn safe_join(root: &Path, entry_name: &str) -> CommandResult<PathBuf> {
    if entry_name.contains('\0') {
        return Err(CommandError::failed(format!(
            "Chemin d'entrée invalide : {entry_name}"
        )));
    }

    // Validation lexicale aussi indépendante du système hôte : sur Unix,
    // Path ne reconnaît pas les préfixes Windows comme Component::Prefix.
    let normalized = entry_name.replace('\\', "/");
    if normalized.starts_with('/') {
        return Err(CommandError::failed(format!(
            "Chemin d'entrée absolu refusé : {entry_name}"
        )));
    }
    if normalized.split('/').any(|component| {
        let bytes = component.as_bytes();
        bytes.len() >= 2 && bytes[0].is_ascii_alphabetic() && bytes[1] == b':'
    }) {
        return Err(CommandError::failed(format!(
            "Préfixe Windows refusé : {entry_name}"
        )));
    }
    if normalized.split('/').any(|component| component == "..") {
        return Err(CommandError::failed(format!(
            "Chemin d'entrée dangereux (..) : {entry_name}"
        )));
    }
    for component in normalized.split('/') {
        validate_windows_component(component, entry_name)?;
    }

    // Utiliser le chemin normalisé pour la jointure aussi : sous Unix, un
    // backslash serait sinon traité comme un caractère de nom de fichier,
    // alors que le listing et les autres plateformes le traitent comme un
    // séparateur.
    let rel = Path::new(&normalized);
    // Au moins un composant normal : rejette les noms vides ou composés
    // uniquement de séparateurs/`./` (couvre l'entrée « . »).
    if !rel.components().any(|c| matches!(c, Component::Normal(_))) {
        return Err(CommandError::failed(format!(
            "Chemin d'entrée invalide : {entry_name}"
        )));
    }
    for component in rel.components() {
        match component {
            Component::Normal(_) | Component::CurDir => {}
            Component::ParentDir => {
                return Err(CommandError::failed(format!(
                    "Chemin d'entrée dangereux (..) : {entry_name}"
                )))
            }
            Component::RootDir | Component::Prefix(_) => {
                return Err(CommandError::failed(format!(
                    "Chemin d'entrée absolu refusé : {entry_name}"
                )))
            }
        }
    }
    Ok(root.join(rel))
}

/// Joint un nom d'entrée à une racine canonique et refuse les liens ou
/// jonctions existants qui pourraient sortir de cette racine. Les composants
/// inexistants seront créés ensuite dans la destination confinée.
fn confined_join(root: &Path, entry_name: &str) -> CommandResult<PathBuf> {
    let root = fs::canonicalize(root).map_err(CommandError::failed)?;
    let candidate = safe_join(&root, entry_name)?;
    let relative = candidate
        .strip_prefix(&root)
        .map_err(|_| CommandError::failed("Chemin d'entrée hors de la destination"))?;
    let mut current = root.clone();

    for component in relative.components() {
        current.push(component.as_os_str());
        match fs::symlink_metadata(&current) {
            Ok(metadata) => {
                if metadata.file_type().is_symlink() {
                    return Err(CommandError::failed(format!(
                        "Lien symbolique refusé dans la destination : {entry_name}"
                    )));
                }
                if current.is_dir() {
                    let canonical = fs::canonicalize(&current).map_err(CommandError::failed)?;
                    if !canonical.starts_with(&root) {
                        return Err(CommandError::failed(format!(
                            "Jonction ou lien hors de la destination : {entry_name}"
                        )));
                    }
                }
            }
            Err(error) if error.kind() == io::ErrorKind::NotFound => break,
            Err(error) => return Err(CommandError::failed(error)),
        }
    }
    Ok(candidate)
}

// ---------------------------------------------------------------------------
// Listing
// ---------------------------------------------------------------------------

/// Normalise le nom d'une entrée de dossier : slash final garanti. Le
/// listing, la sélection et l'affichage s'accordent ainsi sur une seule
/// forme, quel que soit le format (un dossier 7z ou ZIP peut être listé
/// sans slash final).
fn dir_entry_path(mut name: String) -> String {
    if !name.ends_with('/') {
        name.push('/');
    }
    name
}

fn list_zip(path: &Path) -> CommandResult<Vec<ArchiveEntry>> {
    let file = File::open(path).map_err(CommandError::failed)?;
    let mut archive = ZipArchive::new(file).map_err(zip_err)?;
    archive.validate_header_consistency().map_err(zip_err)?;
    let mut entries = Vec::with_capacity(archive.len());
    for index in 0..archive.len() {
        let entry = archive.by_index_raw(index).map_err(zip_err)?;
        let path = entry.name().map_err(zip_err)?.replace('\\', "/");
        let is_dir = entry.is_dir() || path.ends_with('/');
        let encrypted = entry.encrypted();
        entries.push(ArchiveEntry {
            path: if is_dir { dir_entry_path(path) } else { path },
            size: entry.size(),
            compressed_size: entry.compressed_size(),
            is_dir,
            encrypted: Some(encrypted),
        });
    }
    Ok(entries)
}

fn list_rar(path: &Path, password: Option<&str>) -> CommandResult<Vec<ArchiveEntry>> {
    list_rar_with_context(path, password, None)
}

fn list_rar_with_context(
    path: &Path,
    password: Option<&str>,
    ctx: Option<&OpContext>,
) -> CommandResult<Vec<ArchiveEntry>> {
    let archive = match password {
        Some(password) => unrar::Archive::with_password(path, password),
        None => unrar::Archive::new(path),
    };
    let mut open = archive
        .open_for_listing()
        .map_err(|error| rar_context_err(ctx, error))?;
    let mut entries = Vec::new();
    loop {
        if let Some(ctx) = ctx {
            ctx.check()?;
        }
        let before_file = match open
            .read_header()
            .map_err(|error| rar_context_err(ctx, error))?
        {
            Some(next) => next,
            None => {
                if let Some(ctx) = ctx {
                    ctx.check()?;
                }
                return Ok(entries);
            }
        };
        if ctx.is_some() && entries.len() as u64 >= MAX_EXTRACTION_ENTRIES {
            return Err(entry_limit_error());
        }
        let header = before_file.entry();
        let name = header.filename.to_string_lossy().replace('\\', "/");
        let is_dir = header.is_directory() || name.ends_with('/');
        entries.push(ArchiveEntry {
            path: if is_dir && !name.ends_with('/') {
                format!("{name}/")
            } else {
                name
            },
            size: header.unpacked_size,
            // Le crate unrar n'expose pas la taille compressée.
            compressed_size: 0,
            // Le caractère chiffré n'est pas exposé non plus : le champ
            // mot de passe reste affiché.
            encrypted: None,
            is_dir,
        });
        open = before_file
            .skip()
            .map_err(|error| rar_context_err(ctx, error))?;
    }
}

fn list_sevenz(path: &Path, password: Option<&str>) -> CommandResult<Vec<ArchiveEntry>> {
    let password = match password {
        Some(p) => sevenz_rust::Password::from(p),
        None => sevenz_rust::Password::empty(),
    };
    let reader = sevenz_rust::SevenZReader::open(path, password).map_err(sevenz_err)?;
    let archive = reader.archive();
    Ok(archive
        .files
        .iter()
        .filter(|entry| {
            !(entry.is_anti_item() && !entry.is_directory)
                && !(entry.is_directory && (entry.name.is_empty() || entry.name == "."))
        })
        .map(|entry| {
            let path = entry.name.replace('\\', "/");
            ArchiveEntry {
                path: if entry.is_directory {
                    dir_entry_path(path)
                } else {
                    path
                },
                size: entry.size,
                compressed_size: entry.compressed_size,
                is_dir: entry.is_directory,
                // Chiffrement des entrées non exposé par la crate.
                encrypted: None,
            }
        })
        .collect())
}

// ---------------------------------------------------------------------------
// TAR (tar, tar.gz, tar.xz, tar.zst)
// ---------------------------------------------------------------------------

/// Décodeur d'un flux TAR selon la variante détectée.
fn decode_tar_stream(path: &Path, variant: &str) -> CommandResult<Box<dyn Read>> {
    let file = File::open(path).map_err(CommandError::failed)?;
    Ok(match variant {
        "tar" => Box::new(io::BufReader::new(file)),
        "targz" => Box::new(flate2::read::GzDecoder::new(file)),
        "tarxz" => Box::new(xz2::read::XzDecoder::new(file)),
        "tarzst" => Box::new(zstd::stream::read::Decoder::new(file).map_err(CommandError::failed)?),
        other => {
            return Err(CommandError::failed(format!(
                "Variante TAR inconnue : {other}"
            )))
        }
    })
}

/// Valide et normalise le nom d'une entrée TAR : séparateurs `/` et
/// préfixes `./` ; `None` pour l'entrée racine. Les chemins absolus,
/// préfixes Windows et traversées sont refusés, pas silencieusement réécrits.
fn tar_entry_name(name: &str) -> CommandResult<Option<String>> {
    let mut normalized = name.replace('\\', "/");
    while let Some(stripped) = normalized.strip_prefix("./") {
        normalized = stripped.to_string();
    }
    // Entrée racine (« ./ » ou « . ») : rien à extraire.
    if normalized.is_empty() || normalized == "." {
        return Ok(None);
    }
    // Réutilise exactement les mêmes règles que safe_join, y compris sur Unix.
    safe_join(Path::new(""), &normalized)?;
    Ok(Some(normalized))
}

/// Les liens et périphériques TAR ne sont pas matérialisés comme fichiers
/// réguliers : cela pourrait créer un lien vers l'extérieur ou perdre la
/// sémantique de l'archive. Les fichiers creux/contigus sont acceptés comme
/// fichiers réguliers ; la crate TAR reconstruit leur contenu logique.
fn ensure_tar_entry_supported(entry_type: tar::EntryType, name: &str) -> CommandResult<()> {
    if entry_type.is_file()
        || entry_type.is_dir()
        || entry_type.is_gnu_sparse()
        || entry_type.is_contiguous()
    {
        Ok(())
    } else {
        Err(CommandError::failed(format!(
            "Type d'entrée TAR non supporté (lien ou périphérique) : {name}"
        )))
    }
}

fn list_tar(path: &Path, variant: &str) -> CommandResult<Vec<ArchiveEntry>> {
    let reader = decode_tar_stream(path, variant)?;
    let mut archive = tar::Archive::new(reader);
    let mut entries = Vec::new();
    for entry in archive.entries().map_err(CommandError::failed)? {
        let entry = entry.map_err(CommandError::failed)?;
        let Some(path) = tar_entry_name(
            &entry
                .path()
                .map_err(CommandError::failed)?
                .to_string_lossy(),
        )?
        else {
            continue;
        };
        ensure_tar_entry_supported(entry.header().entry_type(), &path)?;
        let is_dir = entry.header().entry_type().is_dir() || path.ends_with('/');
        entries.push(ArchiveEntry {
            path: if is_dir { dir_entry_path(path) } else { path },
            size: entry.size(),
            // Flux compressé : la crate tar ne connaît pas la taille
            // compressée de chaque entrée (comme le RAR).
            compressed_size: 0,
            // Un flux TAR n'est jamais chiffré.
            encrypted: Some(false),
            is_dir,
        });
    }
    Ok(entries)
}

#[tauri::command]
async fn list_archive(path: String, password: Option<String>) -> CommandResult<Vec<ArchiveEntry>> {
    tauri::async_runtime::spawn_blocking(move || {
        let path = native_path(path)?;
        let password = normalize_password(&password)?;
        // Partie de volume (.001…) : réassemblage temporaire avant lecture.
        let (path, _assembled) = resolve_archive_path(&path, None)?;
        list_archive_inner(&path, password)
    })
    .await
    .map_err(CommandError::failed)?
}

/// Clé de collision d'un chemin d'entrée : les dossiers et fichiers partageant
/// le même nom sont ambigus, et Windows ignore la casse.
fn entry_key(name: &str) -> String {
    let normalized = name.replace('\\', "/");
    // Les séparateurs répétés et les composants `.` ne changent pas le
    // chemin filesystem. Les conserver dans la clé laisserait deux entrées
    // ambiguës passer la détection de doublons.
    let components: Vec<String> = normalized
        .split('/')
        .filter(|component| !component.is_empty() && *component != ".")
        .map(|component| {
            if cfg!(windows) {
                component.trim_end_matches([' ', '.']).to_lowercase()
            } else {
                component.to_string()
            }
        })
        .collect();
    components.join("/")
}

fn ensure_unique_entry_paths(entries: &[ArchiveEntry]) -> CommandResult<()> {
    let mut seen = HashSet::new();
    for entry in entries {
        validate_entry_name(&entry.path)?;
        if !seen.insert(entry_key(&entry.path)) {
            return Err(CommandError::failed(format!(
                "Chemin d'entrée dupliqué ou ambigu : {}",
                entry.path
            )));
        }
    }
    Ok(())
}

fn list_archive_inner(path: &Path, password: Option<&str>) -> CommandResult<Vec<ArchiveEntry>> {
    if !path.is_file() {
        return Err(CommandError::failed(format!(
            "Fichier introuvable : {}",
            path.display()
        )));
    }
    let entries = match detect_format(path)? {
        "zip" => list_zip(path),
        "rar" => list_rar(path, password),
        "sevenz" => list_sevenz(path, password),
        variant => list_tar(path, variant), // tar, targz, tarxz, tarzst
    }?;
    ensure_unique_entry_paths(&entries)?;
    Ok(entries)
}

// ---------------------------------------------------------------------------
// Extraction
// ---------------------------------------------------------------------------

fn extract_zip(
    ctx: &OpContext,
    path: &Path,
    dest_dir: &Path,
    password: Option<&str>,
    selection: Option<&HashSet<String>>,
    written: &mut ExtractedFiles,
) -> CommandResult<OperationResult> {
    let file = File::open(path).map_err(CommandError::failed)?;
    let mut archive = ZipArchive::new(file).map_err(zip_err)?;
    archive.validate_header_consistency().map_err(zip_err)?;
    let total = archive.len() as u64;
    ctx.entry_total(total)?;
    let mut files = 0;
    let mut bytes = 0;
    let mut done = 0;
    for index in 0..archive.len() {
        ctx.check()?;
        ctx.entry()?;
        // by_index_raw permet d'inspecter l'entrée avant décompression.
        let header = archive.by_index_raw(index).map_err(zip_err)?;
        let name = header.name().map_err(zip_err)?.replace('\\', "/");
        let is_dir = header.is_dir() || name.ends_with('/');
        let size = header.size();
        let encrypted = header.encrypted();
        drop(header);

        done += 1;
        ctx.progress(done, total, &name);
        written.register(&name)?;

        if let Some(selection) = selection {
            if !is_selected(&name, is_dir, selection) {
                continue;
            }
        }
        let dest = confined_join(dest_dir, &name)?;
        if is_dir {
            create_dir_all_tracked(&dest, written)?;
            continue;
        }
        let mut entry = if encrypted {
            let password = password.ok_or_else(|| CommandError::PasswordRequired {
                message: format!("Mot de passe requis pour l'entrée chiffrée : {name}"),
            })?;
            archive
                .by_index_decrypt(index, password.as_bytes())
                .map_err(zip_err)?
        } else {
            archive.by_index(index).map_err(zip_err)?
        };
        if let Some(parent) = dest.parent() {
            create_dir_all_tracked(parent, written)?;
        }
        let temp = TempPathGuard::new(&dest, "tmp");
        let mut out = fs::OpenOptions::new()
            .write(true)
            .create_new(true)
            .open(temp.path())
            .map_err(CommandError::failed)?;
        copy_with_cancellation(ctx, &mut entry, &mut out)?;
        out.flush().map_err(CommandError::failed)?;
        commit_extracted_file(&dest, temp.path(), written)?;
        files += 1;
        bytes += size;
    }
    Ok(OperationResult {
        files,
        bytes,
        elapsed_ms: 0,
    })
}

fn extract_rar(
    ctx: &OpContext,
    path: &Path,
    dest_dir: &Path,
    password: Option<&str>,
    selection: Option<&HashSet<String>>,
    written: &mut ExtractedFiles,
) -> CommandResult<OperationResult> {
    // Compte d'abord les entrées pour avoir un total de progression.
    let total = list_rar_with_context(path, password, Some(ctx))?.len() as u64;
    ctx.entry_total(total)?;
    let archive = match password {
        Some(password) => unrar::Archive::with_password(path, password),
        None => unrar::Archive::new(path),
    };
    let mut open = archive
        .open_for_processing()
        .map_err(|error| rar_context_err(Some(ctx), error))?;
    let mut files = 0;
    let mut bytes = 0;
    let mut done = 0;
    loop {
        ctx.check()?;
        let before_file = match open
            .read_header()
            .map_err(|error| rar_context_err(Some(ctx), error))?
        {
            Some(next) => next,
            None => {
                ctx.check()?;
                return Ok(OperationResult {
                    files,
                    bytes,
                    elapsed_ms: 0,
                });
            }
        };
        let header = before_file.entry();
        let name = header.filename.to_string_lossy().replace('\\', "/");
        // Cohérent avec list_rar : certains dossiers ne sont signalés que
        // par le slash final.
        let is_dir = header.is_directory() || name.ends_with('/');
        let size = header.unpacked_size;
        ctx.entry()?;
        done += 1;
        ctx.progress(done, total, &name);
        written.register(&name)?;

        let selected = match selection {
            None => true,
            Some(selection) => is_selected(&name, is_dir, selection),
        };
        if !selected {
            open = before_file
                .skip()
                .map_err(|error| rar_context_err(Some(ctx), error))?;
            continue;
        }
        // Le chemin de sortie passe par safe_join : les noms d'entrées RAR
        // sont validés comme ceux des ZIP et 7z (protection zip-slip).
        let dest = confined_join(dest_dir, &name)?;
        if is_dir {
            create_dir_all_tracked(&dest, written)?;
            open = before_file
                .skip()
                .map_err(|error| rar_context_err(Some(ctx), error))?;
            continue;
        }
        if let Some(parent) = dest.parent() {
            create_dir_all_tracked(parent, written)?;
        }
        let temp = TempPathGuard::new(&dest, "tmp");
        // Réserver le chemin évite qu'un extracteur natif utilise un dossier
        // ou un lien préexistant portant le nom temporaire.
        drop(
            fs::OpenOptions::new()
                .write(true)
                .create_new(true)
                .open(temp.path())
                .map_err(CommandError::failed)?,
        );
        fs::remove_file(temp.path()).map_err(CommandError::failed)?;
        // Vérifier la taille déclarée avant l'appel natif, puis ne consommer
        // que la taille réellement extraite (sans pénaliser une entrée dont
        // l'en-tête surestime sa taille).
        ctx.ensure(size)?;
        open = before_file
            .extract_to(temp.path())
            .map_err(|error| rar_context_err(Some(ctx), error))?;
        ensure_regular_file(temp.path())?;
        let actual_size = fs::metadata(temp.path())
            .map_err(CommandError::failed)?
            .len();
        ctx.consume(actual_size)?;
        ctx.check()?;
        commit_extracted_file(&dest, temp.path(), written)?;
        files += 1;
        bytes += actual_size;
    }
}

fn extract_sevenz(
    ctx: &OpContext,
    path: &Path,
    dest_dir: &Path,
    password: Option<&str>,
    selection: Option<&HashSet<String>>,
    written: &mut ExtractedFiles,
) -> CommandResult<OperationResult> {
    let password_provided = password.is_some_and(|password| !password.is_empty());
    let password = match password {
        Some(p) => sevenz_rust::Password::from(p),
        None => sevenz_rust::Password::empty(),
    };
    let mut reader = sevenz_rust::SevenZReader::open(path, password).map_err(sevenz_err)?;
    let total = reader.archive().files.len() as u64;
    ctx.entry_total(total)?;
    let mut result = OperationResult {
        files: 0,
        bytes: 0,
        elapsed_ms: 0,
    };
    let mut failure: Option<CommandError> = None;
    let mut done = 0;
    reader
        .for_each_entries_with_decision(|entry, entry_reader| {
            let mut step = |result: &mut OperationResult,
                            written: &mut ExtractedFiles,
                            entry: &sevenz_rust::SevenZArchiveEntry,
                            entry_reader: &mut dyn Read|
             -> CommandResult<()> {
                ctx.check()?;
                ctx.entry()?;
                done += 1;
                ctx.progress(done, total, &entry.name);
                let name = entry.name.replace('\\', "/");
                let is_dir = entry.is_directory();
                let is_anti = entry.is_anti_item() && !is_dir;
                // certains writers 7z émettent une entrée racine de nom vide.
                if is_dir && (name.is_empty() || name == ".") {
                    return Ok(());
                }
                written.register(&name)?;
                let selected = match selection {
                    None => true,
                    Some(selection) => is_selected(&name, is_dir, selection),
                };
                if !selected {
                    // Il faut tout de même consommer le flux des fichiers
                    // (archives solides), mais pas celui des dossiers/anti-éléments.
                    if !is_dir && !is_anti {
                        copy_sevenz_with_cancellation(
                            ctx,
                            entry_reader,
                            &mut io::sink(),
                            password_provided,
                            false,
                        )?;
                    }
                    return Ok(());
                }
                let dest = confined_join(dest_dir, &name)?;
                if is_anti {
                    // Un anti-élément ne doit jamais être matérialisé en fichier vide.
                    return Ok(());
                }
                if is_dir {
                    create_dir_all_tracked(&dest, written)?;
                    return Ok(());
                }
                if let Some(parent) = dest.parent() {
                    create_dir_all_tracked(parent, written)?;
                }
                let temp = TempPathGuard::new(&dest, "tmp");
                let mut out = fs::OpenOptions::new()
                    .write(true)
                    .create_new(true)
                    .open(temp.path())
                    .map_err(CommandError::failed)?;
                copy_sevenz_with_cancellation(
                    ctx,
                    entry_reader,
                    &mut out,
                    password_provided,
                    true,
                )?;
                out.flush().map_err(CommandError::failed)?;
                commit_extracted_file(&dest, temp.path(), written)?;
                result.files += 1;
                result.bytes += entry.size;
                Ok(())
            };
            match step(&mut result, written, entry, entry_reader) {
                Ok(()) => Ok(sevenz_rust::EntryDecision::Continue),
                Err(error) => {
                    if failure.is_none() {
                        failure = Some(prefer_cancellation(ctx, error));
                    }
                    Ok(sevenz_rust::EntryDecision::Stop)
                }
            }
        })
        .map_err(|error| prefer_cancellation(ctx, sevenz_err(error)))?;
    if let Some(error) = failure {
        return Err(error);
    }
    ctx.check()?;
    Ok(result)
}

/// Extrait les entrées d'un flux TAR. Le flux est décodé séquentiellement
/// (pas de taille compressée par entrée) : la progression est comptée
/// en entrées, sans total global connu d'avance.
fn extract_tar(
    ctx: &OpContext,
    path: &Path,
    dest_dir: &Path,
    variant: &str,
    selection: Option<&HashSet<String>>,
    written: &mut ExtractedFiles,
) -> CommandResult<OperationResult> {
    let reader = decode_tar_stream(path, variant)?;
    let mut archive = tar::Archive::new(reader);
    let mut files = 0;
    let mut bytes = 0;
    let mut done = 0;
    for entry in archive.entries().map_err(CommandError::failed)? {
        ctx.check()?;
        done += 1;
        let mut entry = entry.map_err(CommandError::failed)?;
        let name = entry
            .path()
            .map_err(CommandError::failed)?
            .to_string_lossy()
            .to_string();
        ctx.entry()?;
        ctx.progress(done, 0, &name);
        let Some(name) = tar_entry_name(&name)? else {
            continue;
        };
        ensure_tar_entry_supported(entry.header().entry_type(), &name)?;
        let is_dir = entry.header().entry_type().is_dir() || name.ends_with('/');
        written.register(&name)?;
        if let Some(selection) = selection {
            if !is_selected(&name, is_dir, selection) {
                continue;
            }
        }
        let dest = confined_join(dest_dir, &name)?;
        if is_dir {
            create_dir_all_tracked(&dest, written)?;
            continue;
        }
        if let Some(parent) = dest.parent() {
            create_dir_all_tracked(parent, written)?;
        }
        let temp = TempPathGuard::new(&dest, "tmp");
        let mut out = fs::OpenOptions::new()
            .write(true)
            .create_new(true)
            .open(temp.path())
            .map_err(CommandError::failed)?;
        copy_with_cancellation(ctx, &mut entry, &mut out)?;
        out.flush().map_err(CommandError::failed)?;
        commit_extracted_file(&dest, temp.path(), written)?;
        files += 1;
        bytes += entry.size();
    }
    // Vidange le décodeur pour valider aussi les trailers gzip/xz/zstd.
    let mut reader = archive.into_inner();
    copy_with_cancellation_unbudgeted(ctx, &mut reader, &mut io::sink())?;
    Ok(OperationResult {
        files,
        bytes,
        elapsed_ms: 0,
    })
}

/// Teste un flux TAR : chaque entrée est lue jusqu'au bout (le décodeur
/// gz/xz/zst valide ses sommes de contrôle en fin de flux compressé).
fn test_tar(ctx: &OpContext, path: &Path, variant: &str) -> CommandResult<OperationResult> {
    let reader = decode_tar_stream(path, variant)?;
    let mut archive = tar::Archive::new(reader);
    let mut files = 0;
    let mut bytes = 0;
    let mut done = 0;
    let mut seen = HashSet::new();
    for entry in archive.entries().map_err(CommandError::failed)? {
        ctx.check()?;
        done += 1;
        let mut entry = entry.map_err(CommandError::failed)?;
        let name = entry
            .path()
            .map_err(CommandError::failed)?
            .to_string_lossy()
            .to_string();
        ctx.progress(done, 0, &name);
        let Some(normalized_name) = tar_entry_name(&name)? else {
            continue;
        };
        ensure_tar_entry_supported(entry.header().entry_type(), &normalized_name)?;
        if !seen.insert(entry_key(&normalized_name)) {
            return Err(CommandError::failed(format!(
                "Chemin d'entrée dupliqué ou ambigu : {normalized_name}"
            )));
        }
        if entry.header().entry_type().is_dir() {
            continue;
        }
        copy_with_cancellation(ctx, &mut entry, &mut io::sink())?;
        files += 1;
        bytes += entry.size();
    }
    // Vidange le décodeur pour valider aussi les trailers gzip/xz/zstd.
    let mut reader = archive.into_inner();
    copy_with_cancellation_unbudgeted(ctx, &mut reader, &mut io::sink())?;
    Ok(OperationResult {
        files,
        bytes,
        elapsed_ms: 0,
    })
}

#[tauri::command]
async fn extract_archive(
    app: AppHandle,
    registry: tauri::State<'_, Arc<OperationRegistry>>,
    id: String,
    path: String,
    dest_dir: String,
    password: Option<String>,
    entries: Option<Vec<String>>,
) -> CommandResult<OperationResult> {
    let registry = registry.inner().clone();
    registry.begin(&id)?;
    // L'extraction est bloquante (IO) : exécutée hors du runtime async.
    let task_registry = registry.clone();
    let task_id = id.clone();
    let task = tauri::async_runtime::spawn_blocking(move || {
        let path = native_path(path)?;
        let dest_dir = native_directory(dest_dir)?;
        let budget = available_space(&dest_dir)?.saturating_sub(1024 * 1024);
        task_registry.set_budget(&task_id, budget);
        let password = normalize_password(&password)?;
        let selection: Option<HashSet<String>> =
            entries.map(|entries| entries.into_iter().collect());
        if let Some(selection) = &selection {
            for name in selection {
                validate_entry_name(name)?;
            }
        }
        // Partie de volume (.001…) : réassemblage temporaire avant
        // extraction (le garde-fou supprime la copie en fin d'opération).
        let operation_ctx = OpContext {
            app: Some(&app),
            registry: Some(&task_registry),
            id: &task_id,
        };
        let (path, _assembled) = resolve_archive_path(&path, Some(&operation_ctx))?;
        extract_archive_inner(
            Some(&app),
            Some(&task_registry),
            &task_id,
            &path,
            &dest_dir,
            password,
            selection.as_ref(),
        )
    });
    let result = task.await.map_err(CommandError::failed);
    registry.end(&id);
    result?
}

fn extract_archive_inner(
    app: Option<&AppHandle>,
    registry: Option<&OperationRegistry>,
    id: &str,
    path: &Path,
    dest_dir: &Path,
    password: Option<&str>,
    selection: Option<&HashSet<String>>,
) -> CommandResult<OperationResult> {
    if !path.is_file() {
        return Err(CommandError::failed(format!(
            "Fichier introuvable : {}",
            path.display()
        )));
    }
    if !dest_dir.is_dir() {
        return Err(CommandError::failed(format!(
            "Dossier de destination introuvable : {}",
            dest_dir.display()
        )));
    }
    if let Some(registry) = registry {
        let budget = available_space(dest_dir)?.saturating_sub(1024 * 1024);
        registry.set_budget(id, budget);
    }
    if let Some(selection) = selection {
        for name in selection {
            validate_entry_name(name)?;
        }
    }
    let ctx = OpContext { app, registry, id };
    let mut written = ExtractedFiles::default();
    let start = std::time::Instant::now();
    let mut result = match detect_format(path)? {
        "zip" => extract_zip(&ctx, path, dest_dir, password, selection, &mut written),
        "rar" => extract_rar(&ctx, path, dest_dir, password, selection, &mut written),
        "sevenz" => extract_sevenz(&ctx, path, dest_dir, password, selection, &mut written),
        variant => extract_tar(&ctx, path, dest_dir, variant, selection, &mut written),
    };
    if let Ok(result) = &mut result {
        result.elapsed_ms = start.elapsed().as_millis() as u64;
    }
    // Échec ou annulation : restaurer l'état initial. Succès : supprimer
    // les sauvegardes des fichiers remplacés avec succès.
    if result.is_err() {
        written.clean();
    } else {
        written.finish();
    }
    result
}

/// Demande l'annulation de l'opération identifiée par `id`.
#[tauri::command]
async fn cancel_operation(
    registry: tauri::State<'_, Arc<OperationRegistry>>,
    id: String,
) -> CommandResult<()> {
    registry.cancel(&id);
    Ok(())
}

// ---------------------------------------------------------------------------
// Test d'intégrité
// ---------------------------------------------------------------------------

/// Teste les entrées d'un ZIP : chaque fichier est décompressé jusqu'au
/// bout vers un « sink » — la crate `zip` valide le CRC-32 en fin de
/// lecture (les dossiers n'ont rien à vérifier).
fn test_zip(
    ctx: &OpContext,
    path: &Path,
    password: Option<&str>,
) -> CommandResult<OperationResult> {
    let file = File::open(path).map_err(CommandError::failed)?;
    let mut archive = ZipArchive::new(file).map_err(zip_err)?;
    archive.validate_header_consistency().map_err(zip_err)?;
    let total = archive.len() as u64;
    ctx.entry_total(total)?;
    let mut files = 0;
    let mut bytes = 0;
    let mut done = 0;
    for index in 0..archive.len() {
        ctx.check()?;
        let header = archive.by_index_raw(index).map_err(zip_err)?;
        let name = header.name().map_err(zip_err)?.replace('\\', "/");
        let is_dir = header.is_dir() || name.ends_with('/');
        let size = header.size();
        let encrypted = header.encrypted();
        drop(header);

        done += 1;
        ctx.progress(done, total, &name);
        if is_dir {
            continue;
        }
        let mut entry = if encrypted {
            let password = password.ok_or_else(|| CommandError::PasswordRequired {
                message: format!("Mot de passe requis pour l'entrée chiffrée : {name}"),
            })?;
            archive
                .by_index_decrypt(index, password.as_bytes())
                .map_err(zip_err)?
        } else {
            archive.by_index(index).map_err(zip_err)?
        };
        // La lecture complète déclenche la vérification du CRC-32.
        copy_with_cancellation(ctx, &mut entry, &mut io::sink())?;
        files += 1;
        bytes += size;
    }
    Ok(OperationResult {
        files,
        bytes,
        elapsed_ms: 0,
    })
}

/// Teste les entrées d'un RAR via le test natif d'UnRAR (aucune
/// extraction, le CRC de chaque fichier est vérifié par la bibliothèque).
fn test_rar(
    ctx: &OpContext,
    path: &Path,
    password: Option<&str>,
) -> CommandResult<OperationResult> {
    let total = list_rar_with_context(path, password, Some(ctx))?.len() as u64;
    ctx.entry_total(total)?;
    let archive = match password {
        Some(password) => unrar::Archive::with_password(path, password),
        None => unrar::Archive::new(path),
    };
    let mut open = archive
        .open_for_processing()
        .map_err(|error| rar_context_err(Some(ctx), error))?;
    let mut files = 0;
    let mut bytes = 0;
    let mut done = 0;
    loop {
        ctx.check()?;
        let before_file = match open
            .read_header()
            .map_err(|error| rar_context_err(Some(ctx), error))?
        {
            Some(next) => next,
            None => {
                ctx.check()?;
                return Ok(OperationResult {
                    files,
                    bytes,
                    elapsed_ms: 0,
                });
            }
        };
        let header = before_file.entry();
        let name = header.filename.to_string_lossy().replace('\\', "/");
        let is_dir = header.is_directory() || name.ends_with('/');
        let size = header.unpacked_size;
        done += 1;
        ctx.progress(done, total, &name);
        open = before_file
            .test()
            .map_err(|error| rar_context_err(Some(ctx), error))?;
        if !is_dir {
            files += 1;
            bytes += size;
        }
    }
}

/// Teste les entrées d'un 7z : chaque fichier est lu jusqu'au bout — le
/// lecteur sevenz-rust2 vérifie le CRC de chaque sous-flux.
fn test_sevenz(
    ctx: &OpContext,
    path: &Path,
    password: Option<&str>,
) -> CommandResult<OperationResult> {
    let password_provided = password.is_some_and(|password| !password.is_empty());
    let password = match password {
        Some(p) => sevenz_rust::Password::from(p),
        None => sevenz_rust::Password::empty(),
    };
    let mut reader = sevenz_rust::SevenZReader::open(path, password).map_err(sevenz_err)?;
    let total = reader.archive().files.len() as u64;
    ctx.entry_total(total)?;
    let mut result = OperationResult {
        files: 0,
        bytes: 0,
        elapsed_ms: 0,
    };
    let mut failure: Option<CommandError> = None;
    let mut done = 0;
    reader
        .for_each_entries_with_decision(|entry, entry_reader| {
            let outcome = (|| -> CommandResult<()> {
                ctx.check()?;
                done += 1;
                ctx.progress(done, total, &entry.name);
                if entry.is_directory() || entry.is_anti_item() {
                    return Ok(());
                }
                copy_sevenz_with_cancellation(
                    ctx,
                    entry_reader,
                    &mut io::sink(),
                    password_provided,
                    true,
                )?;
                result.files += 1;
                result.bytes += entry.size;
                Ok(())
            })();
            match outcome {
                Ok(()) => Ok(sevenz_rust::EntryDecision::Continue),
                Err(error) => {
                    if failure.is_none() {
                        failure = Some(prefer_cancellation(ctx, error));
                    }
                    Ok(sevenz_rust::EntryDecision::Stop)
                }
            }
        })
        .map_err(|error| prefer_cancellation(ctx, sevenz_err(error)))?;
    if let Some(error) = failure {
        return Err(error);
    }
    ctx.check()?;
    Ok(result)
}

#[tauri::command]
async fn test_archive(
    app: AppHandle,
    registry: tauri::State<'_, Arc<OperationRegistry>>,
    id: String,
    path: String,
    password: Option<String>,
) -> CommandResult<OperationResult> {
    let registry = registry.inner().clone();
    registry.begin(&id)?;
    let task_registry = registry.clone();
    let task_id = id.clone();
    let task = tauri::async_runtime::spawn_blocking(move || {
        let path = native_path(&path)?;
        let password = normalize_password(&password)?;
        // Partie de volume (.001…) : réassemblage temporaire avant test.
        let operation_ctx = OpContext {
            app: Some(&app),
            registry: Some(&task_registry),
            id: &task_id,
        };
        let (path, _assembled) = resolve_archive_path(&path, Some(&operation_ctx))?;
        test_archive_inner(Some(&app), Some(&task_registry), &task_id, &path, password)
    });
    let result = task.await.map_err(CommandError::failed);
    registry.end(&id);
    result?
}

fn test_archive_inner(
    app: Option<&AppHandle>,
    registry: Option<&OperationRegistry>,
    id: &str,
    path: &Path,
    password: Option<&str>,
) -> CommandResult<OperationResult> {
    if !path.is_file() {
        return Err(CommandError::failed(format!(
            "Fichier introuvable : {}",
            path.display()
        )));
    }
    let ctx = OpContext { app, registry, id };
    let start = std::time::Instant::now();
    let mut result = match detect_format(path)? {
        "zip" => test_zip(&ctx, path, password),
        "rar" => test_rar(&ctx, path, password),
        "sevenz" => test_sevenz(&ctx, path, password),
        variant => test_tar(&ctx, path, variant),
    };
    if let Ok(result) = &mut result {
        result.elapsed_ms = start.elapsed().as_millis() as u64;
    }
    result
}

// ---------------------------------------------------------------------------
// Création d'archives ZIP
// ---------------------------------------------------------------------------

/// Taille au-delà de laquelle un fichier est compressé en flux séquentiel
/// plutôt que dans le pool : `ZipFileBuilder` tamponne chaque entrée
/// compressée en mémoire. Avec au plus 8 workers et 2 messages en file, le
/// seuil de 8 Mio borne ce stock à environ 80 Mio (hors tampon de compression).
const PARALLEL_MAX_FILE_SIZE: u64 = 8 * 1024 * 1024;

/// Nombre de threads de compression. Au-delà de quelques cœurs le disque
/// devient le facteur limitant.
fn worker_count() -> usize {
    std::thread::available_parallelism()
        .map(|n| n.get())
        .unwrap_or(1)
        .min(8)
}

/// Message d'un worker : fichier prêt à être ajouté, ou erreur.
enum CompressedFile {
    Prepared {
        name: String,
        bytes: u64,
        file: zip::write::PreparedZipFile,
    },
    Failed(CommandError),
}

/// Compresse un fichier hors ligne dans un `ZipFileBuilder` : le CRC et les
/// tailles sont calculés au passage, l'entrée peut ensuite être ajoutée
/// telle quelle à l'archive.
fn compress_one(
    ctx: &OpContext,
    stop: &AtomicBool,
    name: &str,
    path: &Path,
    options: EntryOptions<'_>,
) -> CommandResult<(u64, zip::write::PreparedZipFile)> {
    ctx.check()?;
    let mut file = File::open(path).map_err(CommandError::failed)?;
    let mut builder =
        zip::write::ZipFileBuilder::new(name, options).map_err(|e| map_zip_err(e, name))?;
    let mut buffer = vec![0u8; 128 * 1024];
    let mut bytes = 0u64;
    loop {
        if stop.load(Ordering::Relaxed) {
            return Err(CommandError::cancelled());
        }
        let read = file.read(&mut buffer).map_err(CommandError::failed)?;
        if read == 0 {
            break;
        }
        builder
            .write_all(&buffer[..read])
            .map_err(CommandError::failed)?;
        bytes += read as u64;
    }
    let prepared = builder.finish().map_err(|e| map_zip_err(e, name))?;
    ctx.check()?;
    Ok((bytes, prepared))
}

/// Worker du pool : pioche le fichier suivant, le compresse, envoie le
/// résultat au rédacteur. S'arrête dès qu'une erreur ou une annulation est
/// signalée (`stop`), ou quand le rédacteur a quitté (canal fermé).
fn compress_worker(
    ctx: &OpContext,
    files: &[(String, PathBuf)],
    next: &AtomicUsize,
    stop: &AtomicBool,
    options: EntryOptions<'_>,
    tx: mpsc::SyncSender<CompressedFile>,
) {
    loop {
        if stop.load(Ordering::Relaxed) {
            return;
        }
        let index = next.fetch_add(1, Ordering::Relaxed);
        let Some((name, path)) = files.get(index) else {
            return; // plus rien à compresser
        };
        match compress_one(ctx, stop, name, path, options) {
            Ok((bytes, prepared)) => {
                if tx
                    .send(CompressedFile::Prepared {
                        name: name.clone(),
                        bytes,
                        file: prepared,
                    })
                    .is_err()
                {
                    return; // rédacteur parti (erreur ou annulation)
                }
            }
            Err(error) => {
                stop.store(true, Ordering::Relaxed);
                let _ = tx.send(CompressedFile::Failed(error));
                return;
            }
        }
    }
}

/// Vrai si la destination de l'archive se trouve dans un dossier source :
/// l'archive s'inclurait partiellement elle-même.
fn dest_inside_sources(dest: &Path, sources: &[PathBuf]) -> bool {
    let Some(file_name) = dest.file_name() else {
        return false;
    };
    let Some(parent) = dest.parent() else {
        return false;
    };
    let Ok(parent) = parent.canonicalize() else {
        return false;
    };
    let dest_abs = parent.join(file_name);
    sources.iter().any(|source| {
        source
            .canonicalize()
            .is_ok_and(|source| dest_abs.starts_with(source))
    })
}

fn map_zip_err(error: ZipError, name: &str) -> CommandError {
    match error {
        ZipError::UnsupportedArchive(reason) => {
            CommandError::failed(format!("Entrée non supportée ({reason}) : {name}"))
        }
        other => CommandError::failed(format!("{other} — {name}")),
    }
}

/// Refuse les liens dans une source et vérifie qu'un dossier source ne
/// désigne pas une jonction vers l'extérieur de sa racine.
fn ensure_source_path(path: &Path, source_root: &Path) -> CommandResult<()> {
    let metadata = fs::symlink_metadata(path).map_err(CommandError::failed)?;
    if metadata.file_type().is_symlink() {
        return Err(CommandError::failed(format!(
            "Lien symbolique refusé dans les sources : {}",
            path.display()
        )));
    }
    if metadata.is_dir() {
        let canonical_root = fs::canonicalize(source_root).map_err(CommandError::failed)?;
        let canonical_path = fs::canonicalize(path).map_err(CommandError::failed)?;
        if !canonical_path.starts_with(&canonical_root) {
            return Err(CommandError::failed(format!(
                "Jonction hors de la source refusée : {}",
                path.display()
            )));
        }
    } else if !metadata.is_file() {
        return Err(CommandError::failed(format!(
            "Type de source non régulier refusé : {}",
            path.display()
        )));
    }
    Ok(())
}

/// Nom d'un composant de source portable entre les systèmes de fichiers.
/// Les backslashes, deux-points et séparateurs ne doivent pas devenir des
/// entrées ambiguës ou des ADS Windows à la réouverture.
fn source_entry_name(name: &str) -> CommandResult<String> {
    if name.is_empty()
        || name == "."
        || name == ".."
        || name
            .chars()
            .any(|character| matches!(character, '/' | '\\' | ':'))
    {
        return Err(CommandError::failed(format!(
            "Nom de source non portable refusé : {name}"
        )));
    }
    validate_entry_name(name)?;
    Ok(name.to_string())
}

/// Parcourt les sources : ajoute les entrées de dossier à l'archive (dans
/// l'ordre du parcours) et collecte les fichiers à compresser.
fn collect_zip_plan<W: Write + io::Seek>(
    zip: &mut ZipWriter<W>,
    options: EntryOptions<'_>,
    sources: &[PathBuf],
) -> CommandResult<Vec<(String, PathBuf)>> {
    fn walk_dir<W: Write + io::Seek>(
        zip: &mut ZipWriter<W>,
        options: EntryOptions<'_>,
        prefix: &str,
        dir: &Path,
        source_root: &Path,
        files: &mut Vec<(String, PathBuf)>,
        seen: &mut HashSet<String>,
    ) -> CommandResult<()> {
        let entries = fs::read_dir(dir).map_err(CommandError::failed)?;
        for entry in entries {
            let entry = entry.map_err(CommandError::failed)?;
            let path = entry.path();
            let raw_name = entry.file_name().to_string_lossy().to_string();
            let name = source_entry_name(&raw_name)?;
            let zip_name = format!("{prefix}{name}");
            validate_entry_name(&zip_name)?;
            if !seen.insert(entry_key(&zip_name)) {
                return Err(CommandError::failed(format!(
                    "Chemin d'entrée dupliqué ou ambigu : {zip_name}"
                )));
            }
            ensure_source_path(&path, source_root)?;
            if path.is_dir() {
                zip.add_directory(&zip_name, options)
                    .map_err(|e| map_zip_err(e, &zip_name))?;
                walk_dir(
                    zip,
                    options,
                    &format!("{zip_name}/"),
                    &path,
                    source_root,
                    files,
                    seen,
                )?;
            } else {
                files.push((zip_name, path));
            }
        }
        Ok(())
    }

    let mut files = Vec::new();
    let mut seen = HashSet::new();
    for source in sources {
        let raw_name = source
            .file_name()
            .ok_or_else(|| {
                CommandError::failed(format!("Chemin source invalide : {}", source.display()))
            })?
            .to_string_lossy()
            .to_string();
        let name = source_entry_name(&raw_name)?;
        validate_entry_name(&name)?;
        if !seen.insert(entry_key(&name)) {
            return Err(CommandError::failed(format!(
                "Chemin d'entrée dupliqué ou ambigu : {name}"
            )));
        }
        let source_root = fs::canonicalize(source).map_err(CommandError::failed)?;
        ensure_source_path(source, &source_root)?;
        if source.is_dir() {
            zip.add_directory(&name, options)
                .map_err(CommandError::failed)?;
            walk_dir(
                zip,
                options,
                &format!("{name}/"),
                source,
                &source_root,
                &mut files,
                &mut seen,
            )?;
        } else {
            files.push((name, source.clone()));
        }
    }
    Ok(files)
}

/// Compresse et écrit les fichiers dans l'archive. `small` passe par le
/// pool de threads (le rédacteur écrit les entrées au fur et à mesure de
/// leur achèvement) ; `big` — gros fichiers — est compressé en flux,
/// séquentiellement, pour borner la mémoire.
fn compress_and_append<W: Write + io::Seek>(
    ctx: &OpContext,
    zip: &mut ZipWriter<W>,
    small: &[(String, PathBuf)],
    big: &[(String, PathBuf)],
    options: EntryOptions<'_>,
    result: &mut OperationResult,
) -> CommandResult<()> {
    let total = (small.len() + big.len()) as u64;
    let workers = worker_count();
    let next = AtomicUsize::new(0);
    let stop = AtomicBool::new(false);

    let outcome = thread::scope(|scope| -> CommandResult<()> {
        let (tx, rx) = mpsc::sync_channel::<CompressedFile>(2);
        for _ in 0..workers {
            let tx = tx.clone();
            scope.spawn(|| compress_worker(ctx, small, &next, &stop, options, tx));
        }
        drop(tx);

        let mut failure: Option<CommandError> = None;
        let mut committed = 0;
        while failure.is_none() && committed < small.len() {
            // Annulation : on informe les workers et on s'arrête vite ;
            // `drop(rx)` réveille ceux qui attendraient dans `send`.
            if let Err(error) = ctx.check() {
                failure = Some(error);
                break;
            }
            match rx.recv_timeout(std::time::Duration::from_millis(100)) {
                Ok(CompressedFile::Prepared { name, bytes, file }) => {
                    if let Err(error) = zip
                        .add_prepared_file(file)
                        .map_err(|e| map_zip_err(e, &name))
                    {
                        failure = Some(error);
                        break;
                    }
                    result.files += 1;
                    result.bytes += bytes;
                    committed += 1;
                    ctx.progress(result.files, total, &name);
                }
                Ok(CompressedFile::Failed(error)) => {
                    failure = Some(error);
                }
                Err(mpsc::RecvTimeoutError::Timeout) => continue,
                // Canal fermé avant la fin : n'arrive qu'après une erreur
                // (déjà consignée) ; on sort pour éviter un blocage.
                Err(mpsc::RecvTimeoutError::Disconnected) => break,
            }
        }
        stop.store(true, Ordering::Relaxed);
        drop(rx);
        if let Some(error) = failure {
            return Err(error);
        }
        if committed != small.len() {
            return Err(CommandError::failed("Compression interrompue."));
        }
        Ok(())
    });
    outcome?;

    // Gros fichiers : compression en flux, séquentielle. Au-delà de la
    // limite zip32 (32 bits), l'option zip64 (`large_file`) est requise —
    // sans elle la crate zip échoue en cours d'écriture.
    for (name, path) in big {
        ctx.check()?;
        let is_large = fs::metadata(path).map_err(CommandError::failed)?.len() >= u32::MAX as u64;
        let entry_options = if is_large {
            options.large_file(true)
        } else {
            options
        };
        let mut file = File::open(path).map_err(CommandError::failed)?;
        zip.start_file(name, entry_options)
            .map_err(|e| map_zip_err(e, name))?;
        let mut buffer = vec![0u8; 128 * 1024];
        let mut bytes = 0u64;
        loop {
            ctx.check()?;
            let read = file.read(&mut buffer).map_err(CommandError::failed)?;
            ctx.check()?;
            if read == 0 {
                break;
            }
            zip.write_all(&buffer[..read])
                .map_err(CommandError::failed)?;
            bytes += read as u64;
        }
        result.files += 1;
        result.bytes += bytes;
        ctx.progress(result.files, total, name);
    }
    ctx.check()?;
    Ok(())
}

#[tauri::command]
async fn create_zip(
    app: AppHandle,
    registry: tauri::State<'_, Arc<OperationRegistry>>,
    id: String,
    dest: String,
    sources: Vec<String>,
    password: Option<String>,
) -> CommandResult<OperationResult> {
    let registry = registry.inner().clone();
    registry.begin(&id)?;
    // La compression est bloquante (IO) : exécutée hors du runtime async.
    let task_registry = registry.clone();
    let task_id = id.clone();
    let task = tauri::async_runtime::spawn_blocking(move || {
        let dest = native_destination(&dest)?;
        let sources: Vec<PathBuf> = sources
            .into_iter()
            .map(native_path)
            .collect::<CommandResult<_>>()?;
        let password = normalize_password(&password)?;
        create_zip_inner(
            Some(&app),
            Some(&task_registry),
            &task_id,
            &dest,
            &sources,
            password,
        )
    });
    let result = task.await.map_err(CommandError::failed);
    registry.end(&id);
    result?
}

#[allow(clippy::too_many_arguments)]
fn create_zip_inner(
    app: Option<&AppHandle>,
    registry: Option<&OperationRegistry>,
    id: &str,
    dest: &Path,
    sources: &[PathBuf],
    password: Option<&str>,
) -> CommandResult<OperationResult> {
    create_zip_with_limit(
        app,
        registry,
        id,
        dest,
        sources,
        password,
        PARALLEL_MAX_FILE_SIZE,
    )
}

/// `parallel_max_file` : taille limite des fichiers passés au pool ; les
/// fichiers plus gros sont compressés en flux (paramétrable pour les tests).
#[allow(clippy::too_many_arguments)]
fn create_zip_with_limit(
    app: Option<&AppHandle>,
    registry: Option<&OperationRegistry>,
    id: &str,
    dest: &Path,
    sources: &[PathBuf],
    password: Option<&str>,
    parallel_max_file: u64,
) -> CommandResult<OperationResult> {
    if sources.is_empty() {
        return Err(CommandError::failed("Aucun fichier source fourni."));
    }
    ensure_destination_absent(dest)?;
    if dest_inside_sources(dest, sources) {
        return Err(CommandError::failed(
            "La destination se trouve dans un dossier source : l'archive s'inclurait elle-même.",
        ));
    }
    let ctx = OpContext { app, registry, id };
    let mut result = OperationResult {
        files: 0,
        bytes: 0,
        elapsed_ms: 0,
    };
    let start = std::time::Instant::now();
    let file = create_new_file(dest)?;
    let mut zip = ZipWriter::new(file);
    // AES-256 exclusivement (ZipCrypto, cassable, n'est jamais employé).
    let base = SimpleFileOptions::default().compression_method(CompressionMethod::Deflated);
    let options: EntryOptions = match password {
        Some(password) => base.with_aes_encryption(AesMode::Aes256, password),
        None => base,
    };
    // Les dossiers sont écrits pendant le parcours ; les fichiers sont
    // répartis entre le pool parallèle et le flux séquentiel.
    let outcome = collect_zip_plan(&mut zip, options, sources).and_then(|files| {
        let mut small = Vec::new();
        let mut big = Vec::new();
        for (name, path) in files {
            // `ZipFileBuilder` (pool parallèle) refuse les options
            // chiffrées : une création protégée passe intégralement en
            // flux séquentiel via `start_file`.
            let is_big = password.is_some()
                || fs::metadata(&path).is_ok_and(|m| m.len() > parallel_max_file);
            if is_big {
                big.push((name, path));
            } else {
                small.push((name, path));
            }
        }
        compress_and_append(&ctx, &mut zip, &small, &big, options, &mut result)
    });
    // `finish` consomme le writer : la chaîne ci-dessous garantit sa
    // destruction (donc la fermeture du fichier) avant le nettoyage.
    let outcome = outcome.and_then(|_| zip.finish().map_err(CommandError::failed));
    if let Err(error) = outcome {
        // Ne laisse pas d'archive partielle sur disque.
        let _ = fs::remove_file(dest);
        return Err(error);
    }
    result.elapsed_ms = start.elapsed().as_millis() as u64;
    Ok(result)
}

// ---------------------------------------------------------------------------
// Création d'archives 7z
// ---------------------------------------------------------------------------

/// Parcourt les sources et collecte les entrées (dossiers inclus) avec leur
/// nom d'archive — préfixé par le nom de la source, même convention que les
/// ZIP créés.
fn collect_sevenz_plan(
    sources: &[PathBuf],
    ctx: Option<&OpContext>,
) -> CommandResult<Vec<(String, PathBuf)>> {
    fn walk(
        prefix: &str,
        dir: &Path,
        source_root: &Path,
        plan: &mut Vec<(String, PathBuf)>,
        seen: &mut HashSet<String>,
        ctx: Option<&OpContext>,
    ) -> CommandResult<()> {
        if let Some(ctx) = ctx {
            ctx.check()?;
        }
        let entries = fs::read_dir(dir).map_err(CommandError::failed)?;
        let mut children: Vec<(String, PathBuf)> = Vec::new();
        for entry in entries {
            if let Some(ctx) = ctx {
                ctx.check()?;
            }
            let entry = entry.map_err(CommandError::failed)?;
            let path = entry.path();
            ensure_source_path(&path, source_root)?;
            let raw_name = entry.file_name().to_string_lossy().to_string();
            let name = source_entry_name(&raw_name)?;
            let archive_name = format!("{prefix}{name}");
            validate_entry_name(&archive_name)?;
            if !seen.insert(entry_key(&archive_name)) {
                return Err(CommandError::failed(format!(
                    "Chemin d'entrée dupliqué ou ambigu : {archive_name}"
                )));
            }
            children.push((archive_name, path));
        }
        // Ordre déterministe d'une exécution à l'autre.
        children.sort_by(|a, b| a.0.cmp(&b.0));
        for (name, path) in children {
            if let Some(ctx) = ctx {
                ctx.check()?;
            }
            if path.is_dir() {
                plan.push((name.clone(), path.clone()));
                walk(&format!("{name}/"), &path, source_root, plan, seen, ctx)?;
            } else {
                plan.push((name, path));
            }
        }
        Ok(())
    }

    let mut plan = Vec::new();
    let mut seen = HashSet::new();
    for source in sources {
        if let Some(ctx) = ctx {
            ctx.check()?;
        }
        let raw_name = source
            .file_name()
            .ok_or_else(|| {
                CommandError::failed(format!("Chemin source invalide : {}", source.display()))
            })?
            .to_string_lossy()
            .to_string();
        let name = source_entry_name(&raw_name)?;
        validate_entry_name(&name)?;
        if !seen.insert(entry_key(&name)) {
            return Err(CommandError::failed(format!(
                "Chemin d'entrée dupliqué ou ambigu : {name}"
            )));
        }
        let source_root = fs::canonicalize(source).map_err(CommandError::failed)?;
        ensure_source_path(source, &source_root)?;
        plan.push((name.clone(), source.clone()));
        if source.is_dir() {
            walk(
                &format!("{name}/"),
                source,
                &source_root,
                &mut plan,
                &mut seen,
                ctx,
            )?;
        }
    }
    Ok(plan)
}

#[allow(clippy::too_many_arguments)]
fn create_sevenz_inner(
    app: Option<&AppHandle>,
    registry: Option<&OperationRegistry>,
    id: &str,
    dest: &Path,
    sources: &[PathBuf],
    password: Option<&str>,
) -> CommandResult<OperationResult> {
    if sources.is_empty() {
        return Err(CommandError::failed("Aucun fichier source fourni."));
    }
    ensure_destination_absent(dest)?;
    if dest_inside_sources(dest, sources) {
        return Err(CommandError::failed(
            "La destination se trouve dans un dossier source : l'archive s'inclurait elle-même.",
        ));
    }
    let ctx = OpContext { app, registry, id };
    let plan = collect_sevenz_plan(sources, Some(&ctx))
        .map_err(|error| prefer_cancellation(&ctx, error))?;
    let total = plan.iter().filter(|(_, path)| !path.is_dir()).count() as u64;
    let mut result = OperationResult {
        files: 0,
        bytes: 0,
        elapsed_ms: 0,
    };
    let start = std::time::Instant::now();
    let file = create_new_file(dest)?;
    let mut writer = match sevenz_rust::SevenZWriter::new(CancellableIo::new(file, &ctx)) {
        Ok(writer) => writer,
        Err(error) => {
            let _ = fs::remove_file(dest);
            return Err(prefer_cancellation(&ctx, sevenz_err(error)));
        }
    };
    let outcome = (|| -> CommandResult<()> {
        // Chiffrement optionnel : contenu AES-256 (LZMA2 derrière) et,
        // puisque AES figure dans les méthodes, en-tête également chiffré
        // (les noms de fichiers sont protégés).
        if let Some(password) = password {
            writer.set_content_methods(vec![
                sevenz_rust::AesEncoderOptions::new(sevenz_rust::Password::from(password)).into(),
                sevenz_rust::SevenZMethod::LZMA2.into(),
            ]);
        }
        for (name, path) in &plan {
            ctx.check()?;
            let entry = sevenz_rust::SevenZArchiveEntry::from_path(path, name.clone());
            if path.is_dir() {
                writer
                    .push_archive_entry::<&[u8]>(entry, None)
                    .map_err(|error| prefer_cancellation(&ctx, sevenz_err(error)))?;
            } else {
                let file = File::open(path)
                    .map_err(|error| prefer_cancellation(&ctx, CommandError::failed(error)))?;
                let reader = CancellableIo::new(file, &ctx);
                writer
                    .push_archive_entry(entry, Some(reader))
                    .map_err(|error| prefer_cancellation(&ctx, sevenz_err(error)))?;
                result.files += 1;
                result.bytes += fs::metadata(path)
                    .map_err(|error| prefer_cancellation(&ctx, CommandError::failed(error)))?
                    .len();
                ctx.progress(result.files, total, name);
            }
        }
        ctx.check()?;
        Ok(())
    })();
    // `finish` consomme le writer : garanti exécuté (et le fichier fermé)
    // avant le nettoyage éventuel.
    let outcome = outcome.and_then(|_| {
        writer
            .finish()
            .map_err(|error| prefer_cancellation(&ctx, CommandError::failed(error)))
    });
    if let Err(error) = outcome {
        // Ne laisse pas d'archive partielle sur disque.
        let _ = fs::remove_file(dest);
        return Err(error);
    }
    let verification = (|| -> CommandResult<()> {
        if let Some(password) = password {
            ctx.check()?;
            // sevenz-rust2 peut écrire un header brut si sa compression ne
            // suffit pas. Ne jamais laisser une archive présentée comme
            // chiffrée dans ce cas.
            if sevenz_rust::SevenZReader::open(dest, sevenz_rust::Password::empty()).is_ok() {
                return Err(prefer_cancellation(
                    &ctx,
                    CommandError::failed("Le chiffrement de l'en-tête 7z n'a pas pu être garanti."),
                ));
            }
            if let Err(error) =
                sevenz_rust::SevenZReader::open(dest, sevenz_rust::Password::from(password))
            {
                return Err(prefer_cancellation(&ctx, sevenz_err(error)));
            }
            ctx.check()?;
        }
        Ok(())
    })();
    if let Err(error) = verification {
        let _ = fs::remove_file(dest);
        return Err(error);
    }
    result.elapsed_ms = start.elapsed().as_millis() as u64;
    Ok(result)
}

#[tauri::command]
async fn create_sevenz(
    app: AppHandle,
    registry: tauri::State<'_, Arc<OperationRegistry>>,
    id: String,
    dest: String,
    sources: Vec<String>,
    password: Option<String>,
) -> CommandResult<OperationResult> {
    let registry = registry.inner().clone();
    registry.begin(&id)?;
    // La compression est bloquante (IO) : exécutée hors du runtime async.
    let task_registry = registry.clone();
    let task_id = id.clone();
    let task = tauri::async_runtime::spawn_blocking(move || {
        let dest = native_destination(&dest)?;
        let sources: Vec<PathBuf> = sources
            .into_iter()
            .map(native_path)
            .collect::<CommandResult<_>>()?;
        let password = normalize_password(&password)?;
        create_sevenz_inner(
            Some(&app),
            Some(&task_registry),
            &task_id,
            &dest,
            &sources,
            password,
        )
    });
    let result = task.await.map_err(CommandError::failed);
    registry.end(&id);
    result?
}

// ---------------------------------------------------------------------------
// Création d'archives TAR (tar.gz, tar.zst)
// ---------------------------------------------------------------------------

fn create_tar_inner(
    app: Option<&AppHandle>,
    registry: Option<&OperationRegistry>,
    id: &str,
    dest: &Path,
    sources: &[PathBuf],
    variant: &str,
) -> CommandResult<OperationResult> {
    if sources.is_empty() {
        return Err(CommandError::failed("Aucun fichier source fourni."));
    }
    if variant != "targz" && variant != "tarzst" {
        return Err(CommandError::failed(format!(
            "Variante TAR inconnue : {variant}"
        )));
    }
    ensure_destination_absent(dest)?;
    if dest_inside_sources(dest, sources) {
        return Err(CommandError::failed(
            "La destination se trouve dans un dossier source : l'archive s'inclurait elle-même.",
        ));
    }
    let ctx = OpContext { app, registry, id };
    let plan = collect_sevenz_plan(sources, Some(&ctx))
        .map_err(|error| prefer_cancellation(&ctx, error))?;
    let total = plan.iter().filter(|(_, path)| !path.is_dir()).count() as u64;
    let mut result = OperationResult {
        files: 0,
        bytes: 0,
        elapsed_ms: 0,
    };
    let start = std::time::Instant::now();
    let file = CancellableIo::new(create_new_file(dest)?, &ctx);

    fn push_tar_entries<W: Write>(
        ctx: &OpContext,
        builder: &mut tar::Builder<W>,
        plan: &[(String, PathBuf)],
        total: u64,
        result: &mut OperationResult,
    ) -> CommandResult<()> {
        for (name, path) in plan {
            ctx.check()?;
            if path.is_dir() {
                builder
                    .append_dir(name, path)
                    .map_err(|error| prefer_cancellation(ctx, CommandError::failed(error)))?;
            } else {
                let mut file = File::open(path)
                    .map_err(|error| prefer_cancellation(ctx, CommandError::failed(error)))?;
                let size = file
                    .metadata()
                    .map_err(|error| prefer_cancellation(ctx, CommandError::failed(error)))?
                    .len();
                // `append_file` conserve le traitement sparse de la crate tar.
                // La destination reste annulable via `CancellableIo` ; la
                // lecture native d'une source ne peut pas être interrompue.
                builder
                    .append_file(name, &mut file)
                    .map_err(|error| prefer_cancellation(ctx, CommandError::failed(error)))?;
                result.files += 1;
                result.bytes += size;
                ctx.progress(result.files, total, name);
            }
        }
        Ok(())
    }

    let outcome = (|| -> CommandResult<()> {
        match variant {
            "targz" => {
                let encoder = flate2::write::GzEncoder::new(file, flate2::Compression::default());
                let mut builder = tar::Builder::new(encoder);
                builder.follow_symlinks(false);
                push_tar_entries(&ctx, &mut builder, &plan, total, &mut result)?;
                let encoder = builder
                    .into_inner()
                    .map_err(|error| prefer_cancellation(&ctx, CommandError::failed(error)))?;
                encoder
                    .finish()
                    .map_err(|error| prefer_cancellation(&ctx, CommandError::failed(error)))?;
            }
            "tarzst" => {
                let encoder = zstd::stream::write::Encoder::new(file, 0)
                    .map_err(|error| prefer_cancellation(&ctx, CommandError::failed(error)))?;
                let mut builder = tar::Builder::new(encoder);
                builder.follow_symlinks(false);
                push_tar_entries(&ctx, &mut builder, &plan, total, &mut result)?;
                let encoder = builder
                    .into_inner()
                    .map_err(|error| prefer_cancellation(&ctx, CommandError::failed(error)))?;
                encoder
                    .finish()
                    .map_err(|error| prefer_cancellation(&ctx, CommandError::failed(error)))?;
            }
            other => {
                return Err(CommandError::failed(format!(
                    "Variante TAR inconnue : {other}"
                )))
            }
        }
        ctx.check()?;
        Ok(())
    })();
    if let Err(error) = outcome {
        // Ne laisse pas d'archive partielle sur disque.
        let _ = fs::remove_file(dest);
        return Err(error);
    }
    result.elapsed_ms = start.elapsed().as_millis() as u64;
    Ok(result)
}

#[tauri::command]
async fn create_tar(
    app: AppHandle,
    registry: tauri::State<'_, Arc<OperationRegistry>>,
    id: String,
    dest: String,
    sources: Vec<String>,
    variant: String,
) -> CommandResult<OperationResult> {
    let registry = registry.inner().clone();
    registry.begin(&id)?;
    let task_registry = registry.clone();
    let task_id = id.clone();
    let task = tauri::async_runtime::spawn_blocking(move || {
        let dest = native_destination(&dest)?;
        let sources: Vec<PathBuf> = sources
            .into_iter()
            .map(native_path)
            .collect::<CommandResult<_>>()?;
        create_tar_inner(
            Some(&app),
            Some(&task_registry),
            &task_id,
            &dest,
            &sources,
            &variant,
        )
    });
    let result = task.await.map_err(CommandError::failed);
    registry.end(&id);
    result?
}

// ---------------------------------------------------------------------------
// Aperçu avant extraction
// ---------------------------------------------------------------------------

/// Taille maximale d'une entrée prévisualisable.
const PREVIEW_MAX_BYTES: u64 = 4 * 1024 * 1024;

#[derive(Debug, Serialize)]
#[serde(rename_all = "camelCase")]
struct PreviewPayload {
    kind: &'static str,
    mime: &'static str,
    /// Texte pour « text », base64 pour « image ».
    content: String,
    truncated: bool,
}

/// Extensions reconnues pour l'aperçu (texte et images).
fn preview_kind(name: &str) -> Option<(&'static str, &'static str)> {
    let ext = name
        .rsplit('.')
        .next()
        .map(|e| e.to_ascii_lowercase())
        .unwrap_or_default();
    match ext.as_str() {
        "txt" | "md" | "json" | "xml" | "csv" | "js" | "ts" | "tsx" | "jsx" | "py" | "rs"
        | "toml" | "yml" | "yaml" | "ini" | "cfg" | "conf" | "log" | "html" | "css" | "c" | "h"
        | "cpp" | "hpp" | "java" | "go" | "sh" | "bat" | "sql" => {
            Some(("text", "text/plain; charset=utf-8"))
        }
        "png" => Some(("image", "image/png")),
        "jpg" | "jpeg" => Some(("image", "image/jpeg")),
        "gif" => Some(("image", "image/gif")),
        "webp" => Some(("image", "image/webp")),
        "bmp" => Some(("image", "image/bmp")),
        "ico" => Some(("image", "image/x-icon")),
        "svg" => Some(("image", "image/svg+xml")),
        _ => None,
    }
}

/// Lit au plus `cap + 1` octets et refuse le dépassement. La capacité
/// allouée dépend du cap, jamais de la taille déclarée par l'en-tête.
fn read_bounded(reader: &mut dyn Read, cap: u64) -> CommandResult<Vec<u8>> {
    read_bounded_impl(reader, cap, command_io_error)
}

fn read_bounded_impl(
    reader: &mut dyn Read,
    cap: u64,
    map_error: impl Fn(io::Error) -> CommandError,
) -> CommandResult<Vec<u8>> {
    let capacity = usize::try_from(cap).map_err(|_| too_large(cap))?;
    let mut bytes = Vec::with_capacity(capacity);
    let mut limited = reader.take(cap.saturating_add(1));
    limited.read_to_end(&mut bytes).map_err(map_error)?;
    if bytes.len() as u64 > cap {
        return Err(too_large(bytes.len() as u64));
    }
    Ok(bytes)
}

/// Lit le contenu d'une entrée en mémoire (cap appliqué avant lecture).
fn entry_bytes_zip(
    path: &Path,
    entry_name: &str,
    password: Option<&str>,
    cap: u64,
) -> CommandResult<Vec<u8>> {
    let file = File::open(path).map_err(CommandError::failed)?;
    let mut archive = ZipArchive::new(file).map_err(zip_err)?;
    archive.validate_header_consistency().map_err(zip_err)?;
    for index in 0..archive.len() {
        let header = archive.by_index_raw(index).map_err(zip_err)?;
        let name = header.name().map_err(zip_err)?.replace('\\', "/");
        let size = header.size();
        let encrypted = header.encrypted();
        drop(header);
        if entry_matches(&name, entry_name) {
            if size > cap {
                return Err(too_large(size));
            }
            let mut entry = if encrypted {
                let password = password.ok_or_else(CommandError::password_required)?;
                archive
                    .by_index_decrypt(index, password.as_bytes())
                    .map_err(zip_err)?
            } else {
                archive.by_index(index).map_err(zip_err)?
            };
            return read_bounded(&mut entry, cap);
        }
    }
    Err(not_found(entry_name))
}

fn entry_bytes_rar(
    path: &Path,
    entry_name: &str,
    password: Option<&str>,
    cap: u64,
) -> CommandResult<Vec<u8>> {
    let archive = match password {
        Some(password) => unrar::Archive::with_password(path, password),
        None => unrar::Archive::new(path),
    };
    let mut open = archive.open_for_processing().map_err(rar_err)?;
    loop {
        let before_file = match open.read_header().map_err(rar_err)? {
            Some(next) => next,
            None => return Err(not_found(entry_name)),
        };
        let header = before_file.entry();
        let name = header.filename.to_string_lossy().replace('\\', "/");
        if entry_matches(&name, entry_name) {
            let size = header.unpacked_size;
            if size > cap {
                return Err(too_large(size));
            }
            // `unrar 0.5.8` ne propose pas de lecture en flux bornée :
            // `read()` accumule tous les callbacks dans une Vec. On utilise
            // donc un fichier temporaire privé, puis une lecture bornée, sans
            // jamais écrire dans la destination de l'utilisateur.
            let temp = create_temp_dir("preview-rar")?;
            let temp_path = temp.0.join("entry");
            let _next = before_file.extract_to(&temp_path).map_err(rar_err)?;
            let metadata = fs::symlink_metadata(&temp_path).map_err(CommandError::failed)?;
            if metadata.file_type().is_symlink() || !metadata.is_file() {
                return Err(CommandError::failed(
                    "Entrée RAR non régulière refusée pour l'aperçu.",
                ));
            }
            if metadata.len() > cap {
                return Err(too_large(metadata.len()));
            }
            let mut file = File::open(&temp_path).map_err(CommandError::failed)?;
            return read_bounded(&mut file, cap);
        }
        open = before_file.skip().map_err(rar_err)?;
    }
}

fn entry_bytes_sevenz(
    path: &Path,
    entry_name: &str,
    password: Option<&str>,
    cap: u64,
) -> CommandResult<Vec<u8>> {
    let password_provided = password.is_some_and(|password| !password.is_empty());
    let password = match password {
        Some(p) => sevenz_rust::Password::from(p),
        None => sevenz_rust::Password::empty(),
    };
    let mut reader = sevenz_rust::SevenZReader::open(path, password).map_err(sevenz_err)?;
    let mut outcome: Option<CommandResult<Vec<u8>>> = None;
    reader
        .for_each_entries_with_decision(|entry, entry_reader| {
            if outcome.is_some() {
                return Ok(sevenz_rust::EntryDecision::Stop);
            }
            if entry.is_anti_item() && !entry.is_directory() {
                return Ok(sevenz_rust::EntryDecision::Continue);
            }
            if entry_matches(entry.name.as_str(), entry_name) {
                if entry.size > cap {
                    outcome = Some(Err(too_large(entry.size)));
                    return Ok(sevenz_rust::EntryDecision::Stop);
                }
                outcome = Some(read_bounded_impl(entry_reader, cap, |error| {
                    sevenz_read_error(error, password_provided)
                }));
                // Entrée trouvée : arrêt du parcours, y compris les blocs
                // suivants d'une archive solide.
                Ok(sevenz_rust::EntryDecision::Stop)
            } else {
                // Il faut consommer le flux (archives solides).
                match io::copy(entry_reader, &mut io::sink()) {
                    Ok(_) => Ok(sevenz_rust::EntryDecision::Continue),
                    Err(e) => {
                        outcome = Some(Err(sevenz_read_error(e, password_provided)));
                        Ok(sevenz_rust::EntryDecision::Stop)
                    }
                }
            }
        })
        .map_err(sevenz_err)?;
    outcome.unwrap_or_else(|| Err(not_found(entry_name)))
}

fn entry_bytes_tar(
    path: &Path,
    entry_name: &str,
    variant: &str,
    cap: u64,
) -> CommandResult<Vec<u8>> {
    let reader = decode_tar_stream(path, variant)?;
    let mut archive = tar::Archive::new(reader);
    for entry in archive.entries().map_err(CommandError::failed)? {
        let mut entry = entry.map_err(CommandError::failed)?;
        let name = entry
            .path()
            .map_err(CommandError::failed)?
            .to_string_lossy()
            .to_string();
        let Some(name) = tar_entry_name(&name)? else {
            continue;
        };
        ensure_tar_entry_supported(entry.header().entry_type(), &name)?;
        if entry_matches(&name, entry_name) {
            let size = entry.header().size().map_err(CommandError::failed)?;
            if size > cap {
                return Err(too_large(size));
            }
            return read_bounded(&mut entry, cap);
        }
    }
    Err(not_found(entry_name))
}

/// Compare les chemins normalisés complets. Un suffixe ou un basename
/// pourrait désigner deux entrées différentes (`a/note.txt`, `b/note.txt`).
fn entry_matches(name: &str, wanted: &str) -> bool {
    let name = name.replace('\\', "/");
    let wanted = wanted.replace('\\', "/");
    name.trim_end_matches('/') == wanted.trim_end_matches('/')
}

fn too_large(size: u64) -> CommandError {
    CommandError::failed(format!(
        "Entrée trop volumineuse pour un aperçu : {size} octets (max {PREVIEW_MAX_BYTES})."
    ))
}

fn not_found(entry_name: &str) -> CommandError {
    CommandError::failed(format!("Entrée introuvable : {entry_name}"))
}

#[tauri::command]
async fn preview_entry(
    path: String,
    entry_name: String,
    password: Option<String>,
) -> CommandResult<PreviewPayload> {
    tauri::async_runtime::spawn_blocking(move || {
        let path = native_path(&path)?;
        let password = normalize_password(&password)?;
        validate_entry_name(&entry_name)?;
        let (path, _assembled) = resolve_archive_path(&path, None)?;
        preview_entry_inner(&path, &entry_name, password)
    })
    .await
    .map_err(CommandError::failed)?
}

fn preview_entry_inner(
    path: &Path,
    entry_name: &str,
    password: Option<&str>,
) -> CommandResult<PreviewPayload> {
    if !path.is_file() {
        return Err(CommandError::failed(format!(
            "Fichier introuvable : {}",
            path.display()
        )));
    }
    validate_entry_name(entry_name)?;
    let Some((kind, mime)) = preview_kind(entry_name) else {
        return Err(CommandError::failed(
            "Aperçu non disponible pour ce type de fichier.",
        ));
    };
    let format = detect_format(path)?;
    let bytes = match format {
        "zip" => entry_bytes_zip(path, entry_name, password, PREVIEW_MAX_BYTES)?,
        "rar" => entry_bytes_rar(path, entry_name, password, PREVIEW_MAX_BYTES)?,
        "sevenz" => entry_bytes_sevenz(path, entry_name, password, PREVIEW_MAX_BYTES)?,
        variant => entry_bytes_tar(path, entry_name, variant, PREVIEW_MAX_BYTES)?,
    };
    let content = match kind {
        "text" => String::from_utf8_lossy(&bytes).into_owned(),
        // Images : base64, consommé par le frontend en data URL.
        _ => base64::engine::general_purpose::STANDARD.encode(&bytes),
    };
    Ok(PreviewPayload {
        kind,
        mime,
        content,
        truncated: false,
    })
}

// ---------------------------------------------------------------------------
// Sommes de contrôle (SHA-256)
// ---------------------------------------------------------------------------

#[derive(Serialize)]
#[serde(rename_all = "camelCase")]
struct ChecksumResult {
    checksum: String,
    bytes: u64,
    /// Nom du fichier haché (base, sans suffixe de volume).
    file_name: String,
}

fn sha256_file(path: &Path) -> CommandResult<(String, u64)> {
    use sha2::{Digest, Sha256};
    let mut file = File::open(path).map_err(CommandError::failed)?;
    let mut hasher = Sha256::new();
    let bytes = io::copy(&mut file, &mut hasher).map_err(CommandError::failed)?;
    let checksum: String = hasher
        .finalize()
        .iter()
        .map(|b| format!("{b:02x}"))
        .collect();
    Ok((checksum, bytes))
}

#[tauri::command]
async fn checksum_archive(path: String) -> CommandResult<ChecksumResult> {
    tauri::async_runtime::spawn_blocking(move || {
        let path = native_path(&path)?;
        let (resolved, _assembled) = resolve_archive_path(&path, None)?;
        if !resolved.is_file() {
            return Err(CommandError::failed(format!(
                "Fichier introuvable : {}",
                path.display()
            )));
        }
        detect_format(&resolved)?;
        let (checksum, bytes) = sha256_file(&resolved)?;
        let file_name = resolved
            .file_name()
            .map(|n| n.to_string_lossy().to_string())
            .unwrap_or_default();
        Ok(ChecksumResult {
            checksum,
            bytes,
            file_name,
        })
    })
    .await
    .map_err(CommandError::failed)?
}

/// Écrit un fichier `.sha256` (« <hash>  <nom> ») à côté de l'archive.
#[tauri::command]
async fn export_checksum(path: String, dest: String) -> CommandResult<ChecksumResult> {
    tauri::async_runtime::spawn_blocking(move || {
        let path = native_path(&path)?;
        let dest = native_destination(&dest)?;
        let (resolved, _assembled) = resolve_archive_path(&path, None)?;
        if !resolved.is_file() {
            return Err(CommandError::failed(format!(
                "Fichier introuvable : {}",
                path.display()
            )));
        }
        detect_format(&resolved)?;
        let (checksum, bytes) = sha256_file(&resolved)?;
        let file_name = resolved
            .file_name()
            .map(|n| n.to_string_lossy().to_string())
            .unwrap_or_default();
        write_new_file(&dest, &format!("{checksum}  {file_name}\n"))?;
        Ok(ChecksumResult {
            checksum,
            bytes,
            file_name,
        })
    })
    .await
    .map_err(CommandError::failed)?
}

// ---------------------------------------------------------------------------
// Découpage en volumes (.001, .002, …)
// ---------------------------------------------------------------------------

/// Maximum de parties par archive (numérotation sur 3 chiffres).
const MAX_VOLUME_PARTS: u32 = 999;

/// Vrai si `path` est la partie `NNN` d'une archive découpée ; retourne
/// le chemin de base (sans l'extension `.NNN`).
fn volume_base(path: &Path) -> Option<PathBuf> {
    let ext = path.extension()?.to_str()?;
    if ext.len() == 3 && ext.bytes().all(|b| b.is_ascii_digit()) {
        Some(path.with_extension(""))
    } else {
        None
    }
}

/// Chemin de la partie `index` de la base donnée.
fn volume_part(base: &Path, index: u32) -> PathBuf {
    let mut name = base.as_os_str().to_os_string();
    name.push(format!(".{index:03}"));
    PathBuf::from(name)
}

/// Dossier temporaire supprimé à la destruction du garde (même en cas
/// d'erreur) : jamais de résidu après une opération sur volumes.
struct TempDirGuard(PathBuf);

impl Drop for TempDirGuard {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.0);
    }
}

static TEMP_DIR_COUNTER: AtomicUsize = AtomicUsize::new(0);

/// Crée un répertoire temporaire avec `create_dir`, sans suivre un répertoire
/// préexistant ou un lien. Le compteur et l'horloge rendent les collisions
/// très improbables ; `AlreadyExists` est simplement réessayé.
fn create_temp_dir(tag: &str) -> CommandResult<TempDirGuard> {
    for _ in 0..100 {
        let id = TEMP_DIR_COUNTER.fetch_add(1, Ordering::Relaxed);
        let path = std::env::temp_dir().join(format!(
            "librerar-{tag}-{}-{}-{}",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap_or_default()
                .as_nanos(),
            id
        ));
        match fs::create_dir(&path) {
            Ok(()) => return Ok(TempDirGuard(path)),
            Err(error) if error.kind() == io::ErrorKind::AlreadyExists => continue,
            Err(error) => return Err(CommandError::failed(error)),
        }
    }
    Err(CommandError::failed(
        "Impossible de créer un répertoire temporaire unique.",
    ))
}

/// Archive réassemblée depuis des parties de volumes.
struct Assembled {
    _temp: TempDirGuard,
    archive: PathBuf,
}

/// Réassemble les parties de l'archive dont `part` est un élément
/// (`xxx.001`, `xxx.002`, …) dans un fichier temporaire. `None` si `part`
/// n'est pas une partie de volume.
fn assemble_volumes(part: &Path, ctx: Option<&OpContext>) -> CommandResult<Option<Assembled>> {
    let Some(base) = volume_base(part) else {
        return Ok(None);
    };
    // Toutes les parties consécutives à partir de .001. Après le premier
    // trou, toute partie supplémentaire est une orpheline : la réassembler
    // partiellement produirait une archive tronquée sans erreur visible.
    let mut parts = Vec::new();
    let mut gap = false;
    for index in 1..=MAX_VOLUME_PARTS {
        let path = volume_part(&base, index);
        match fs::symlink_metadata(&path) {
            Ok(metadata) => {
                if gap {
                    return Err(CommandError::failed(format!(
                        "Trou ou partie orpheline dans la suite de volumes : {}",
                        path.display()
                    )));
                }
                if metadata.file_type().is_symlink() {
                    return Err(CommandError::failed(format!(
                        "Lien symbolique refusé dans les volumes : {}",
                        path.display()
                    )));
                }
                if !metadata.is_file() {
                    return Err(CommandError::failed(format!(
                        "Partie de volume non régulière refusée : {}",
                        path.display()
                    )));
                }
                parts.push(path);
            }
            Err(error) if error.kind() == io::ErrorKind::NotFound => gap = true,
            Err(error) => return Err(CommandError::failed(error)),
        }
    }
    if parts.is_empty() {
        return Err(CommandError::failed(
            "Aucune suite de volumes trouvée (attendu : .001, .002, …).",
        ));
    }
    let requested_index = part
        .extension()
        .and_then(|extension| extension.to_str())
        .and_then(|extension| extension.parse::<u32>().ok())
        .ok_or_else(|| CommandError::failed("Index de volume invalide."))?;
    let requested = volume_part(&base, requested_index);
    if !parts.iter().any(|path| path == &requested) {
        return Err(CommandError::failed(format!(
            "Partie de volume demandée absente : {}",
            requested.display()
        )));
    }
    let Some(archive_name) = base.file_name() else {
        return Err(CommandError::failed("Nom de volume invalide."));
    };
    let guard = create_temp_dir("join")?;
    let temp_dir = guard.0.clone();
    let archive = temp_dir.join(archive_name);
    {
        let mut out = create_new_file(&archive)?;
        for path in &parts {
            if let Some(ctx) = ctx {
                ctx.check()?;
            }
            let mut file = File::open(path).map_err(CommandError::failed)?;
            if let Some(ctx) = ctx {
                copy_with_cancellation(ctx, &mut file, &mut out)?;
            } else {
                io::copy(&mut file, &mut out).map_err(CommandError::failed)?;
            }
            if let Some(ctx) = ctx {
                ctx.check()?;
            }
        }
        out.flush().map_err(CommandError::failed)?;
        if let Some(ctx) = ctx {
            ctx.check()?;
        }
    }
    Ok(Some(Assembled {
        _temp: guard,
        archive,
    }))
}

/// Résout le chemin d'opération : archive simple → inchangée ; partie de
/// volume → archive réassemblée (temporaire, nettoyée via `Assembled`).
fn resolve_archive_path(
    path: &Path,
    ctx: Option<&OpContext>,
) -> CommandResult<(PathBuf, Option<Assembled>)> {
    match assemble_volumes(path, ctx)? {
        Some(assembled) => {
            let archive = assembled.archive.clone();
            Ok((archive, Some(assembled)))
        }
        None => Ok((path.to_path_buf(), None)),
    }
}

/// Découpe `src` en parties de `part_size` octets nommées
/// `dest_base.001`, `.002`, … Progression et annulation comme les autres
/// opérations ; en cas d'échec, les parties déjà écrites sont supprimées.
#[allow(clippy::too_many_arguments)]
fn split_archive_inner(
    app: Option<&AppHandle>,
    registry: Option<&OperationRegistry>,
    id: &str,
    src: &Path,
    dest_base: &Path,
    part_size: u64,
) -> CommandResult<OperationResult> {
    if part_size == 0 {
        return Err(CommandError::failed(
            "La taille de volume doit être d'au moins 1 octet.",
        ));
    }
    if !src.is_file() {
        return Err(CommandError::failed(format!(
            "Fichier introuvable : {}",
            src.display()
        )));
    }
    if volume_base(src).is_some() {
        return Err(CommandError::failed(
            "Ce fichier est déjà une partie de volume.",
        ));
    }
    // Les parties doivent pouvoir être rouvertes : la base conserve un
    // format compatible avec la source, sans suffixe de volume résiduel.
    let source_format = detect_format(src).map_err(|_| {
        CommandError::failed("La source doit être une archive aux formats pris en charge.")
    })?;
    let dest_format = detect_format(dest_base).map_err(|_| {
        CommandError::failed(
            "La base des volumes doit conserver une extension d'archive compatible.",
        )
    })?;
    if source_format != dest_format {
        return Err(CommandError::failed(format!(
            "La base des volumes doit utiliser le format {source_format}, pas {dest_format}."
        )));
    }
    // Aucune partie existante ne doit être écrasée, y compris une partie
    // au-delà de celles qui seraient nécessaires ou une partie orpheline.
    // symlink_metadata détecte aussi les liens cassés, que Path::exists
    // pourrait ne pas voir.
    for index in 1..=MAX_VOLUME_PARTS {
        let path = volume_part(dest_base, index);
        match fs::symlink_metadata(&path) {
            Ok(_) => {
                return Err(CommandError::failed(format!(
                    "La destination existe déjà : {}",
                    path.display()
                )))
            }
            Err(error) if error.kind() == io::ErrorKind::NotFound => {}
            Err(error) => return Err(CommandError::failed(error)),
        }
    }
    if let Some(parent) = dest_base.parent() {
        if !parent.as_os_str().is_empty() {
            fs::create_dir_all(parent).map_err(CommandError::failed)?;
        }
    }
    let ctx = OpContext { app, registry, id };
    let total = fs::metadata(src).map_err(CommandError::failed)?.len();
    if total.div_ceil(part_size) > MAX_VOLUME_PARTS as u64 {
        return Err(CommandError::failed(format!(
            "Trop de volumes requis (maximum {MAX_VOLUME_PARTS})."
        )));
    }
    let mut result = OperationResult {
        files: 0,
        bytes: 0,
        elapsed_ms: 0,
    };
    let start = std::time::Instant::now();
    let mut src_file = File::open(src).map_err(CommandError::failed)?;
    let mut buffer = vec![0u8; 128 * 1024];
    let mut written: Vec<PathBuf> = Vec::new();
    let outcome = (|| -> CommandResult<()> {
        loop {
            ctx.check()?;
            let mut remaining = part_size;
            let part_path = volume_part(dest_base, (written.len() + 1) as u32);
            let mut out = create_new_file(&part_path)?;
            written.push(part_path);
            let mut wrote_any = false;
            while remaining > 0 {
                ctx.check()?;
                let want = if remaining > buffer.len() as u64 {
                    buffer.len()
                } else {
                    remaining as usize
                };
                let read = src_file
                    .read(&mut buffer[..want])
                    .map_err(CommandError::failed)?;
                ctx.check()?;
                if read == 0 {
                    if !wrote_any {
                        // Fermer le handle avant suppression, indispensable
                        // sous Windows. Un fichier vide conserve toutefois sa
                        // unique partie `.001` pour un round-trip explicite.
                        drop(out);
                        if total == 0 && written.len() == 1 {
                            result.files = 1;
                            ctx.progress(0, total, "partie 001");
                        } else {
                            // Fichier terminé exactement à la frontière d'une
                            // partie : la partie vide n'est pas écrite.
                            let path = written.pop().unwrap();
                            let _ = fs::remove_file(path);
                        }
                    }
                    return Ok(());
                }
                out.write_all(&buffer[..read])
                    .map_err(CommandError::failed)?;
                wrote_any = true;
                remaining -= read as u64;
                result.bytes += read as u64;
                result.files = written.len() as u64;
                ctx.progress(result.bytes, total, &format!("partie {:03}", written.len()));
            }
            result.files = written.len() as u64;
        }
    })();
    match outcome {
        Ok(()) => {
            result.elapsed_ms = start.elapsed().as_millis() as u64;
            Ok(result)
        }
        Err(error) => {
            // Échec ou annulation : aucune partie résiduelle.
            for path in &written {
                let _ = fs::remove_file(path);
            }
            Err(error)
        }
    }
}

#[tauri::command]
async fn split_archive(
    app: AppHandle,
    registry: tauri::State<'_, Arc<OperationRegistry>>,
    id: String,
    src: String,
    dest_base: String,
    part_size: u64,
) -> CommandResult<OperationResult> {
    let registry = registry.inner().clone();
    registry.begin(&id)?;
    let task_registry = registry.clone();
    let task_id = id.clone();
    let task = tauri::async_runtime::spawn_blocking(move || {
        let src = native_path(&src)?;
        let dest_base = native_destination(&dest_base)?;
        split_archive_inner(
            Some(&app),
            Some(&task_registry),
            &task_id,
            &src,
            &dest_base,
            part_size,
        )
    });
    let result = task.await.map_err(CommandError::failed);
    registry.end(&id);
    result?
}

// ---------------------------------------------------------------------------
// Point d'entrée Tauri
// ---------------------------------------------------------------------------

#[cfg_attr(mobile, tauri::mobile_entry_point)]
pub fn run() {
    tauri::Builder::default()
        .plugin(tauri_plugin_dialog::init())
        .plugin(tauri_plugin_opener::init())
        .manage(Arc::new(OperationRegistry::default()))
        .invoke_handler(tauri::generate_handler![
            list_archive,
            extract_archive,
            create_zip,
            create_sevenz,
            create_tar,
            test_archive,
            split_archive,
            preview_entry,
            checksum_archive,
            export_checksum,
            cancel_operation
        ])
        .run(tauri::generate_context!())
        .expect("erreur au lancement de LibreRAR");
}

// ---------------------------------------------------------------------------
// Tests
// ---------------------------------------------------------------------------

#[cfg(test)]
mod tests {
    use super::*;

    fn temp_root(tag: &str) -> PathBuf {
        let dir = std::env::temp_dir().join(format!(
            "librerar-{tag}-{}-{}",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap()
                .as_millis()
        ));
        fs::create_dir_all(&dir).unwrap();
        dir
    }

    fn write(path: &Path, content: &str) {
        if let Some(parent) = path.parent() {
            fs::create_dir_all(parent).unwrap();
        }
        fs::write(path, content).unwrap();
    }

    /// Fabrique un ZIP avec les entrées données (nom, contenu ; `/` final =
    /// dossier).
    fn make_zip(path: &Path, entries: &[(&str, &str)]) {
        let file = File::create(path).unwrap();
        let mut zip = ZipWriter::new(file);
        let options = SimpleFileOptions::default();
        for (name, content) in entries {
            if name.ends_with('/') {
                zip.add_directory(name.trim_end_matches('/'), options)
                    .unwrap();
            } else {
                zip.start_file(*name, options).unwrap();
                zip.write_all(content.as_bytes()).unwrap();
            }
        }
        zip.finish().unwrap();
    }

    fn selection(paths: &[&str]) -> HashSet<String> {
        paths.iter().map(|p| p.to_string()).collect()
    }

    fn extract(
        archive: &Path,
        out: &Path,
        password: Option<&str>,
        selection: Option<&HashSet<String>>,
    ) -> CommandResult<OperationResult> {
        extract_archive_inner(None, None, "", archive, out, password, selection)
    }

    #[test]
    fn safe_join_refuse_la_traversee_de_chemin() {
        let root = Path::new("dest");
        assert!(safe_join(root, "../secret.txt").is_err());
        assert!(safe_join(root, "a/../../secret.txt").is_err());
        assert!(safe_join(root, "/absolu.txt").is_err());
        assert!(safe_join(root, "..\\secret.txt").is_err());
        assert!(safe_join(root, "C:/windows/evil.txt").is_err());
        assert!(safe_join(root, "dossier/C:/evil.txt").is_err());
        assert!(safe_join(root, "dossier/..\\secret.txt").is_err());
        assert!(safe_join(root, "//server/share/evil.txt").is_err());
        assert!(safe_join(root, "C:\\windows\\evil.txt").is_err());
        assert!(safe_join(root, "dossier/fichier.txt").is_ok());
        // Noms vides ou composés uniquement de points/`./` : refusés.
        assert!(safe_join(root, ".").is_err());
        assert!(safe_join(root, "./").is_err());
        assert!(safe_join(root, "\u{0}").is_err());
        assert!(safe_join(root, "./ok.txt").is_ok());
        assert_eq!(
            safe_join(root, "dossier\\fichier.txt").unwrap(),
            root.join("dossier/fichier.txt")
        );
        assert_eq!(
            entry_key("./dossier//fichier.txt/"),
            entry_key("dossier/fichier.txt")
        );
        for invalid in ["file:ads.txt", "CON.txt", "com1", "fichier ", "fichier."] {
            assert!(
                safe_join(root, invalid).is_err(),
                "composant accepté : {invalid}"
            );
        }
    }

    #[test]
    fn chemins_natifs_exigent_un_absolu_sans_traversee_ou_nul() {
        let absolute = std::env::temp_dir().join("librerar-native.zip");
        assert!(native_path(absolute.to_string_lossy()).is_ok());
        assert!(native_path("relative.zip").is_err());
        assert!(native_path("bad\0path.zip").is_err());
        let traversal = absolute
            .parent()
            .unwrap()
            .join("..")
            .join("librerar-native.zip");
        assert!(native_path(traversal.to_string_lossy()).is_err());
    }

    #[test]
    fn lecture_bornee_refuse_un_flux_trop_long() {
        let mut reader = io::Cursor::new(vec![b'x'; 32]);
        let error = read_bounded(&mut reader, 8).unwrap_err();
        assert!(error.to_string().contains("trop volumineuse"));

        let mut exact = io::Cursor::new(b"12345678".to_vec());
        assert_eq!(read_bounded(&mut exact, 8).unwrap(), b"12345678");
    }

    #[cfg(unix)]
    #[test]
    fn confined_join_refuse_un_lien_vers_l_exterieur() {
        use std::os::unix::fs::symlink;

        let root = temp_root("confined");
        let outside = temp_root("confined-outside");
        let dest = root.join("dest");
        fs::create_dir(&dest).unwrap();
        write(&outside.join("secret.txt"), "secret");
        symlink(&outside, dest.join("link")).unwrap();
        symlink(outside.join("secret.txt"), dest.join("final")).unwrap();

        assert!(confined_join(&dest, "link/evil.txt").is_err());
        assert!(confined_join(&dest, "final").is_err());
        assert!(confined_join(&dest, "dossier/fichier.txt").is_ok());
        assert!(!outside.join("evil.txt").exists());

        fs::remove_dir_all(&root).unwrap();
        fs::remove_dir_all(&outside).unwrap();
    }

    #[cfg(unix)]
    #[test]
    fn creation_refuse_un_lien_de_destination() {
        use std::os::unix::fs::symlink;

        let root = temp_root("destination-symlink");
        let source_dir = root.join("sources");
        write(&source_dir.join("a.txt"), "contenu");
        let outside = root.join("outside.txt");
        write(&outside, "ne pas écraser");

        let zip_dest = root.join("out.zip");
        let sevenz_dest = root.join("out.7z");
        let tar_dest = root.join("out.tar.gz");
        symlink(&outside, &zip_dest).unwrap();
        symlink(&outside, &sevenz_dest).unwrap();
        symlink(&outside, &tar_dest).unwrap();
        assert!(create_zip_inner(
            None,
            None,
            "",
            &zip_dest,
            std::slice::from_ref(&source_dir),
            None
        )
        .is_err());
        assert!(create_sevenz_inner(
            None,
            None,
            "",
            &sevenz_dest,
            std::slice::from_ref(&source_dir),
            None
        )
        .is_err());
        assert!(create_tar_inner(None, None, "", &tar_dest, &[source_dir], "targz").is_err());
        assert_eq!(fs::read_to_string(&outside).unwrap(), "ne pas écraser");

        let broken = root.join("broken.sha256");
        symlink(root.join("missing"), &broken).unwrap();
        assert!(write_new_file(&broken, "hash").is_err());
        assert!(!root.join("missing").exists());

        fs::remove_dir_all(&root).unwrap();
    }

    #[test]
    fn mot_de_passe_blanc_est_ignore() {
        let blank = Some("   ".to_string());
        assert!(normalize_password(&blank).unwrap().is_none());
        let password = Some(" secret ".to_string());
        assert_eq!(normalize_password(&password).unwrap(), Some(" secret "));
        assert!(normalize_password(&Some("a\0b".to_string())).is_err());
    }

    #[test]
    fn creation_tar_variante_invalide_ne_laisse_pas_de_fichier() {
        let root = temp_root("tar-invalid-variant");
        let source_dir = root.join("sources");
        write(&source_dir.join("a.txt"), "contenu");
        let dest = root.join("invalide.tar.gz");

        let error = create_tar_inner(None, None, "", &dest, &[source_dir], "tar").unwrap_err();
        assert!(error.to_string().contains("Variante TAR inconnue"));
        assert!(!dest.exists());

        fs::remove_dir_all(&root).unwrap();
    }

    #[cfg(unix)]
    #[test]
    fn creation_refuse_un_lien_dans_les_sources() {
        use std::os::unix::fs::symlink;

        let root = temp_root("source-symlink");
        let source_dir = root.join("sources");
        let outside = root.join("outside.txt");
        write(&outside, "ne pas archiver");
        fs::create_dir_all(&source_dir).unwrap();
        symlink(&outside, source_dir.join("lien.txt")).unwrap();

        assert!(collect_sevenz_plan(std::slice::from_ref(&source_dir), None).is_err());
        let dest = root.join("test.zip");
        assert!(create_zip_inner(None, None, "", &dest, &[source_dir], None).is_err());
        assert!(!dest.exists());

        fs::remove_dir_all(&root).unwrap();
    }

    #[cfg(unix)]
    #[test]
    fn creation_refuse_noms_non_portables_et_doublons() {
        let root = temp_root("source-names");
        let bad_dir = root.join("bad");
        write(&bad_dir.join("..\\evil.txt"), "ne pas archiver");
        assert!(collect_sevenz_plan(std::slice::from_ref(&bad_dir), None).is_err());
        let bad_dest = root.join("bad.zip");
        assert!(create_zip_inner(None, None, "", &bad_dest, &[bad_dir], None).is_err());
        assert!(!bad_dest.exists());

        let first = root.join("first/sources");
        let second = root.join("second/sources");
        write(&first.join("a.txt"), "A");
        write(&second.join("b.txt"), "B");
        let duplicate_dest = root.join("duplicate.zip");
        assert!(
            create_zip_inner(None, None, "", &duplicate_dest, &[first, second], None,).is_err()
        );
        assert!(!duplicate_dest.exists());
        fs::remove_dir_all(&root).unwrap();
    }

    #[test]
    fn operation_id_duplique_et_annulation_pendant_copie() {
        struct CancelOnRead<'a> {
            registry: &'a OperationRegistry,
            id: &'a str,
            sent: bool,
        }
        impl Read for CancelOnRead<'_> {
            fn read(&mut self, buffer: &mut [u8]) -> io::Result<usize> {
                if self.sent {
                    return Ok(0);
                }
                self.sent = true;
                self.registry.cancel(self.id);
                buffer[0] = b'x';
                Ok(1)
            }
        }

        let registry = OperationRegistry::default();
        registry.begin("op-copy").unwrap();
        assert!(registry.begin("op-copy").is_err());
        let ctx = OpContext {
            app: None,
            registry: Some(&registry),
            id: "op-copy",
        };
        let mut reader = CancelOnRead {
            registry: &registry,
            id: "op-copy",
            sent: false,
        };
        let mut out = Vec::new();
        assert!(matches!(
            copy_with_cancellation(&ctx, &mut reader, &mut out),
            Err(CommandError::Cancelled { .. })
        ));
        registry.end("op-copy");
    }

    #[test]
    fn adaptateur_io_signale_annulation_sans_retry() {
        struct CancelOnRead<'a> {
            registry: &'a OperationRegistry,
        }
        impl Read for CancelOnRead<'_> {
            fn read(&mut self, buffer: &mut [u8]) -> io::Result<usize> {
                self.registry.cancel("op-io-read");
                buffer[0] = b'x';
                Ok(1)
            }
        }

        struct CancelOnWrite<'a> {
            registry: &'a OperationRegistry,
        }
        impl Write for CancelOnWrite<'_> {
            fn write(&mut self, buffer: &[u8]) -> io::Result<usize> {
                self.registry.cancel("op-io-write");
                Ok(buffer.len())
            }

            fn flush(&mut self) -> io::Result<()> {
                Ok(())
            }
        }

        struct CancelOnFlush<'a> {
            registry: &'a OperationRegistry,
        }
        impl Write for CancelOnFlush<'_> {
            fn write(&mut self, buffer: &[u8]) -> io::Result<usize> {
                Ok(buffer.len())
            }

            fn flush(&mut self) -> io::Result<()> {
                self.registry.cancel("op-io-flush");
                Ok(())
            }
        }

        struct CancelOnSeek<'a> {
            registry: &'a OperationRegistry,
        }
        impl io::Seek for CancelOnSeek<'_> {
            fn seek(&mut self, _position: io::SeekFrom) -> io::Result<u64> {
                self.registry.cancel("op-io-seek");
                Ok(0)
            }
        }

        let registry = OperationRegistry::default();
        registry.begin("op-io-read").unwrap();
        let ctx = OpContext {
            app: None,
            registry: Some(&registry),
            id: "op-io-read",
        };
        let inner = CancelOnRead {
            registry: &registry,
        };
        let mut reader = CancellableIo::new(inner, &ctx);
        let mut output = Vec::new();
        let error = reader.read_to_end(&mut output).unwrap_err();
        assert_eq!(error.kind(), io::ErrorKind::Other);
        assert!(matches!(ctx.check(), Err(CommandError::Cancelled { .. })));
        registry.end("op-io-read");

        registry.begin("op-io-write").unwrap();
        let ctx = OpContext {
            app: None,
            registry: Some(&registry),
            id: "op-io-write",
        };
        let inner = CancelOnWrite {
            registry: &registry,
        };
        let mut writer = CancellableIo::new(inner, &ctx);
        let error = writer.write_all(b"x").unwrap_err();
        assert_eq!(error.kind(), io::ErrorKind::Other);
        assert!(matches!(ctx.check(), Err(CommandError::Cancelled { .. })));
        registry.end("op-io-write");

        registry.begin("op-io-flush").unwrap();
        let ctx = OpContext {
            app: None,
            registry: Some(&registry),
            id: "op-io-flush",
        };
        let inner = CancelOnFlush {
            registry: &registry,
        };
        let mut writer = CancellableIo::new(inner, &ctx);
        let error = writer.flush().unwrap_err();
        assert_eq!(error.kind(), io::ErrorKind::Other);
        registry.end("op-io-flush");

        registry.begin("op-io-seek").unwrap();
        let ctx = OpContext {
            app: None,
            registry: Some(&registry),
            id: "op-io-seek",
        };
        let inner = CancelOnSeek {
            registry: &registry,
        };
        let mut reader = CancellableIo::new(inner, &ctx);
        let error = io::Seek::seek(&mut reader, io::SeekFrom::Start(0)).unwrap_err();
        assert_eq!(error.kind(), io::ErrorKind::Other);
        registry.end("op-io-seek");
    }

    #[test]
    fn annulation_hors_operation_est_ignoree() {
        let registry = OperationRegistry::default();
        registry.cancel("op-x");
        assert!(!registry.is_cancelled("op-x"));

        registry.begin("op-1").unwrap();
        registry.cancel("op-1");
        assert!(registry.is_cancelled("op-1"));
        registry.end("op-1");
        assert!(!registry.is_cancelled("op-1"));
    }

    #[test]
    fn annulation_concurrente_ne_laisse_pas_de_jeton() {
        for _ in 0..100 {
            let registry = Arc::new(OperationRegistry::default());
            registry.begin("op-race").unwrap();
            let other = registry.clone();
            let handle = thread::spawn(move || other.cancel("op-race"));
            registry.end("op-race");
            handle.join().unwrap();
            assert!(!registry.is_cancelled("op-race"));
        }
    }

    #[test]
    fn budget_extraction_refuse_le_depassement() {
        let registry = OperationRegistry::default();
        registry.begin("op-budget").unwrap();
        registry.set_budget("op-budget", 4);
        let ctx = OpContext {
            app: None,
            registry: Some(&registry),
            id: "op-budget",
        };
        let mut reader = io::Cursor::new(b"12345".to_vec());
        let mut out = Vec::new();
        assert!(copy_with_cancellation(&ctx, &mut reader, &mut out).is_err());
        registry.end("op-budget");
        // Après end, l'absence de budget ne bloque plus les autres opérations.
        registry.consume_budget("op-budget", 100).unwrap();
    }

    #[test]
    fn quota_entrees_extraction_est_borne() {
        let registry = OperationRegistry::default();
        registry.begin("op-entries").unwrap();
        registry
            .entries
            .lock()
            .unwrap()
            .insert("op-entries".to_string(), MAX_EXTRACTION_ENTRIES - 1);
        let ctx = OpContext {
            app: None,
            registry: Some(&registry),
            id: "op-entries",
        };
        ctx.entry().unwrap();
        assert!(ctx.entry().is_err());
        assert!(ctx.entry_total(MAX_EXTRACTION_ENTRIES).is_ok());
        assert!(ctx.entry_total(MAX_EXTRACTION_ENTRIES + 1).is_err());
        registry.end("op-entries");
    }

    #[test]
    fn creation_parallelise_roundtrip() {
        let root = temp_root("parallel");
        let source_dir = root.join("sources");
        for i in 0..50 {
            write(
                &source_dir.join(format!("sub/f{i}.txt")),
                &format!("contenu {i}"),
            );
        }
        let archive = root.join("test.zip");

        let created = create_zip_inner(
            None,
            None,
            "",
            &archive,
            std::slice::from_ref(&source_dir),
            None,
        )
        .unwrap();
        assert_eq!(created.files, 50);
        // « contenu 0 »…« contenu 49 » : 10 fichiers de 9 octets + 40 de 10.
        assert_eq!(created.bytes, 10 * 9 + 40 * 10);

        let entries = list_archive_inner(&archive, None).unwrap();
        assert_eq!(
            entries.iter().filter(|e| !e.is_dir).count(),
            50,
            "chaque fichier doit apparaître dans le listing"
        );

        let out = root.join("out");
        fs::create_dir_all(&out).unwrap();
        let extracted = extract(&archive, &out, None, None).unwrap();
        assert_eq!(extracted.files, 50);
        assert_eq!(
            fs::read_to_string(out.join("sources/sub/f49.txt")).unwrap(),
            "contenu 49"
        );

        fs::remove_dir_all(&root).unwrap();
    }

    #[test]
    fn gros_fichiers_compresses_en_flux() {
        // Seuil abaissé à 1 octet : tous les fichiers passent par le
        // chemin séquentiel (streaming) — même résultat, même contenu.
        let root = temp_root("flux");
        let source_dir = root.join("sources");
        write(&source_dir.join("a.txt"), "contenu A");
        write(&source_dir.join("b.txt"), "contenu B");
        let archive = root.join("test.zip");

        let created = create_zip_with_limit(
            None,
            None,
            "",
            &archive,
            std::slice::from_ref(&source_dir),
            None,
            1,
        )
        .unwrap();
        assert_eq!(created.files, 2);

        let out = root.join("out");
        fs::create_dir_all(&out).unwrap();
        let extracted = extract(&archive, &out, None, None).unwrap();
        assert_eq!(extracted.files, 2);
        assert_eq!(
            fs::read_to_string(out.join("sources/a.txt")).unwrap(),
            "contenu A"
        );

        fs::remove_dir_all(&root).unwrap();
    }

    #[test]
    fn roundtrip_zip() {
        let root = temp_root("zip");
        let source_dir = root.join("sources");
        write(&source_dir.join("a.txt"), "contenu A");
        write(&source_dir.join("sous-dossier/b.txt"), "contenu B");
        let archive = root.join("test.zip");

        let created = create_zip_inner(
            None,
            None,
            "",
            &archive,
            std::slice::from_ref(&source_dir),
            None,
        )
        .unwrap();
        assert_eq!(created.files, 2);

        let entries = list_archive_inner(&archive, None).unwrap();
        let names: Vec<String> = entries.iter().map(|e| e.path.clone()).collect();
        assert!(names.contains(&"sources/a.txt".to_string()));
        assert!(names.contains(&"sources/sous-dossier/b.txt".to_string()));

        // Extraction complète
        let out = root.join("out");
        fs::create_dir_all(&out).unwrap();
        let extracted = extract(&archive, &out, None, None).unwrap();
        assert_eq!(extracted.files, 2);
        assert_eq!(
            fs::read_to_string(out.join("sources/a.txt")).unwrap(),
            "contenu A"
        );

        // Extraction sélective : seul b.txt est écrit
        let out2 = root.join("out2");
        fs::create_dir_all(&out2).unwrap();
        extract(
            &archive,
            &out2,
            None,
            Some(&selection(&["sources/sous-dossier/b.txt"])),
        )
        .unwrap();
        assert!(out2.join("sources/sous-dossier/b.txt").is_file());
        assert!(!out2.join("sources/a.txt").exists());

        fs::remove_dir_all(&root).unwrap();
    }

    #[test]
    fn roundtrip_zip_chiffre_aes256() {
        let root = temp_root("zip-crypt");
        let source_dir = root.join("sources");
        write(&source_dir.join("a.txt"), "contenu secret");
        write(&source_dir.join("sous/b.txt"), "contenu également secret");
        let archive = root.join("secret.zip");
        let password = "mot-de-passe-secret";

        let created = create_zip_inner(
            None,
            None,
            "",
            &archive,
            std::slice::from_ref(&source_dir),
            Some(password),
        )
        .unwrap();
        assert_eq!(created.files, 2);

        // Le listing (en-têtes seuls) reste possible sans mot de passe.
        let entries = list_archive_inner(&archive, None).unwrap();
        assert_eq!(entries.iter().filter(|e| !e.is_dir).count(), 2);
        // Les fichiers sont bien annoncés chiffrés (les entrées de
        // dossier n'embarquent aucune donnée et restent en clair).
        let file = File::open(&archive).unwrap();
        let mut zip = ZipArchive::new(file).unwrap();
        for index in 0..zip.len() {
            let header = zip.by_index_raw(index).unwrap();
            assert!(header.is_dir() || header.encrypted());
        }

        // Extraction sans mot de passe : échec typé.
        let out = root.join("out");
        fs::create_dir_all(&out).unwrap();
        let error = extract(&archive, &out, None, None).unwrap_err();
        assert!(matches!(error, CommandError::PasswordRequired { .. }));
        assert!(!out.join("sources/a.txt").exists());

        // Extraction avec un mauvais mot de passe : échec typé.
        let error = extract(&archive, &out, Some("mauvais"), None).unwrap_err();
        assert!(matches!(error, CommandError::PasswordRequired { .. }));
        assert!(!out.join("sources/a.txt").exists());

        // Extraction avec le bon mot de passe : round-trip complet.
        let extracted = extract(&archive, &out, Some(password), None).unwrap();
        assert_eq!(extracted.files, 2);
        assert_eq!(
            fs::read_to_string(out.join("sources/a.txt")).unwrap(),
            "contenu secret"
        );

        fs::remove_dir_all(&root).unwrap();
    }

    #[test]
    fn selection_dun_dossier_extrait_son_contenu_sans_collision() {
        let root = temp_root("sel");
        let archive = root.join("test.zip");
        make_zip(
            &archive,
            &[
                ("notes", "fichier nommé notes"),
                ("notes/a.txt", "contenu A"),
                ("d/", ""),
                ("d/x.txt", "contenu X"),
                ("d2/y.txt", "contenu Y"),
            ],
        );

        let out = root.join("out");
        fs::create_dir_all(&out).unwrap();
        // Sélection du dossier « d/ » et du fichier « notes/a.txt ».
        extract(
            &archive,
            &out,
            None,
            Some(&selection(&["d/", "notes/a.txt"])),
        )
        .unwrap();

        assert!(out.join("d/x.txt").is_file());
        assert!(out.join("notes/a.txt").is_file());
        // Le fichier « notes » (collision de préfixe avec « notes/a.txt »)
        // n'a pas été extrait : « notes » est resté un dossier.
        assert!(out.join("notes").is_dir());
        assert!(!out.join("notes").is_file());
        // « d2 » n'a rien à voir avec « d ».
        assert!(!out.join("d2/y.txt").exists());

        fs::remove_dir_all(&root).unwrap();
    }

    #[test]
    fn extraction_echouee_ne_laisse_pas_de_fichiers_partiels() {
        let root = temp_root("partial");
        let archive = root.join("test.zip");
        // L'entrée « ../evil.txt » est refusée par safe_join après que
        // « dir/a.txt » a déjà été écrit : fichier et dossier implicite sont
        // tous deux nettoyés.
        make_zip(
            &archive,
            &[("dir/a.txt", "contenu A"), ("../evil.txt", "malware")],
        );

        let out = root.join("out");
        fs::create_dir_all(&out).unwrap();
        assert!(extract(&archive, &out, None, None).is_err());
        assert!(!out.join("dir/a.txt").exists());
        assert!(!out.join("dir").exists());
        assert!(!out.join("evil.txt").exists());

        fs::remove_dir_all(&root).unwrap();
    }

    #[test]
    fn extraction_echouee_restaure_les_fichiers_existants() {
        let root = temp_root("rollback-existing");
        let archive = root.join("test.zip");
        make_zip(
            &archive,
            &[
                ("nouveau.txt", "nouveau"),
                ("existant.txt", "remplacement"),
                ("../evil.txt", "malware"),
            ],
        );

        let out = root.join("out");
        fs::create_dir_all(&out).unwrap();
        let existing = out.join("existant.txt");
        write(&existing, "original");

        assert!(extract(&archive, &out, None, None).is_err());
        assert_eq!(fs::read_to_string(&existing).unwrap(), "original");
        assert!(!out.join("nouveau.txt").exists());
        assert!(!out.join("evil.txt").exists());
        assert!(!fs::read_dir(&out).unwrap().any(|entry| entry
            .unwrap()
            .file_name()
            .to_string_lossy()
            .contains(".librerar-")));

        fs::remove_dir_all(&root).unwrap();
    }

    #[test]
    fn extraction_reussie_remplace_sans_laisser_de_sauvegarde() {
        let root = temp_root("replace-existing");
        let archive = root.join("test.zip");
        make_zip(&archive, &[("existant.txt", "remplacement")]);

        let out = root.join("out");
        fs::create_dir_all(&out).unwrap();
        let existing = out.join("existant.txt");
        write(&existing, "original");

        extract(&archive, &out, None, None).unwrap();
        assert_eq!(fs::read_to_string(&existing).unwrap(), "remplacement");
        assert!(!fs::read_dir(&out).unwrap().any(|entry| entry
            .unwrap()
            .file_name()
            .to_string_lossy()
            .contains(".librerar-")));

        fs::remove_dir_all(&root).unwrap();
    }

    #[test]
    fn creation_dans_un_dossier_source_est_refusee() {
        let root = temp_root("selfinc");
        let source_dir = root.join("sources");
        write(&source_dir.join("a.txt"), "contenu A");
        let dest = source_dir.join("auto.zip");

        let error = create_zip_inner(
            None,
            None,
            "",
            &dest,
            std::slice::from_ref(&source_dir),
            None,
        )
        .unwrap_err();
        assert!(error.to_string().contains("dossier source"));
        assert!(!dest.exists());

        fs::remove_dir_all(&root).unwrap();
    }

    #[test]
    fn selection_dun_dossier_ne_capte_pas_un_fichier_homonyme() {
        let root = temp_root("dossier-homonyme");
        let archive = root.join("test.zip");
        make_zip(
            &archive,
            &[("d", "fichier homonyme"), ("d/x.txt", "contenu X")],
        );

        let out = root.join("out");
        fs::create_dir_all(&out).unwrap();
        extract(&archive, &out, None, Some(&selection(&["d/"]))).unwrap();
        assert!(out.join("d").is_dir());
        assert_eq!(
            fs::read_to_string(out.join("d/x.txt")).unwrap(),
            "contenu X"
        );

        fs::remove_dir_all(&root).unwrap();
    }

    #[test]
    fn selection_dun_fichier_ne_capte_pas_un_dossier_homonyme() {
        let root = temp_root("homonyme");
        let archive = root.join("test.zip");
        make_zip(
            &archive,
            &[
                ("notes", "fichier nommé notes"),
                ("notes/a.txt", "contenu A"),
                ("d/", ""),
                ("d/x.txt", "contenu X"),
            ],
        );

        let out = root.join("out");
        fs::create_dir_all(&out).unwrap();
        // Sélection du seul fichier « notes » : son homonyme dossier
        // (« notes/a.txt ») ne doit pas être extrait.
        extract(&archive, &out, None, Some(&selection(&["notes"]))).unwrap();
        assert!(out.join("notes").is_file());
        assert!(!out.join("notes/a.txt").exists());
        assert!(!out.join("d/x.txt").exists());

        fs::remove_dir_all(&root).unwrap();
    }

    #[test]
    fn extraction_sevenz_s_arrette_au_premier_chemin_invalide() {
        let root = temp_root("7z-stop");
        let source = root.join("source.txt");
        write(&source, "contenu");
        let archive = root.join("malicious.7z");
        let file = File::create(&archive).unwrap();
        let mut writer = sevenz_rust::SevenZWriter::new(file).unwrap();
        for name in ["../premier.txt", "../second.txt"] {
            let entry = sevenz_rust::SevenZArchiveEntry::from_path(&source, name.to_string());
            writer
                .push_archive_entry(entry, Some(&b"contenu"[..]))
                .unwrap();
        }
        let _ = writer.finish().unwrap();

        let out = root.join("out");
        fs::create_dir_all(&out).unwrap();
        let error = extract(&archive, &out, None, None).unwrap_err();
        assert!(
            error.to_string().contains("premier"),
            "le premier échec doit être conservé : {error}"
        );
        assert!(!out.join("second.txt").exists());

        fs::remove_dir_all(&root).unwrap();
    }

    #[test]
    fn roundtrip_sevenz() {
        let root = temp_root("7z");
        let source_dir = root.join("sources");
        write(&source_dir.join("a.txt"), "contenu A");
        write(&source_dir.join("b.txt"), "contenu B");
        write(&source_dir.join("sous/c.txt"), "contenu C");
        let archive = root.join("test.7z");

        sevenz_rust::compress_to_path(&source_dir, &archive).unwrap();

        let entries = list_archive_inner(&archive, None).unwrap();
        assert!(entries.iter().any(|e| e.path == "a.txt"));
        // Les dossiers sont listés avec un slash final, quel que soit le format.
        if let Some(dir_entry) = entries.iter().find(|e| e.is_dir) {
            assert!(
                dir_entry.path.ends_with('/'),
                "dossier sans slash final : {}",
                dir_entry.path
            );
        }

        let out = root.join("out");
        fs::create_dir_all(&out).unwrap();
        let extracted = extract(&archive, &out, None, None).unwrap();
        assert_eq!(extracted.files, 3);
        fs::remove_dir_all(&root).unwrap();
    }

    #[test]
    fn annulation_arrete_lextraction() {
        let root = temp_root("cancel");
        let source_dir = root.join("sources");
        write(&source_dir.join("a.txt"), "contenu A");
        write(&source_dir.join("b.txt"), "contenu B");
        let archive = root.join("test.zip");
        create_zip_inner(None, None, "", &archive, &[source_dir], None).unwrap();

        let registry = OperationRegistry::default();
        registry.begin("op-1").unwrap();
        registry.cancel("op-1");
        let out = root.join("out");
        fs::create_dir_all(&out).unwrap();
        let error =
            extract_archive_inner(None, Some(&registry), "op-1", &archive, &out, None, None)
                .unwrap_err();
        assert!(matches!(error, CommandError::Cancelled { .. }));

        fs::remove_dir_all(&root).unwrap();
    }

    #[test]
    fn extraction_annulee_ne_laisse_rien() {
        let root = temp_root("cancel-clean");
        let archive = root.join("test.zip");
        make_zip(&archive, &[("a.txt", "contenu A"), ("b.txt", "contenu B")]);

        let registry = OperationRegistry::default();
        registry.begin("op-1").unwrap();
        registry.cancel("op-1");
        let out = root.join("out");
        fs::create_dir_all(&out).unwrap();
        assert!(
            extract_archive_inner(None, Some(&registry), "op-1", &archive, &out, None, None)
                .is_err()
        );
        assert!(!out.join("a.txt").exists());
        assert!(!out.join("b.txt").exists());

        fs::remove_dir_all(&root).unwrap();
    }

    #[test]
    fn creation_annulee_ne_laisse_pas_darchive_partielle() {
        let root = temp_root("cancel-create");
        let source_dir = root.join("sources");
        write(&source_dir.join("a.txt"), "contenu A");
        let archive = root.join("partiel.zip");

        let registry = OperationRegistry::default();
        registry.begin("op-2").unwrap();
        registry.cancel("op-2");
        let error = create_zip_inner(None, Some(&registry), "op-2", &archive, &[source_dir], None)
            .unwrap_err();
        assert!(matches!(error, CommandError::Cancelled { .. }));
        assert!(!archive.exists());

        fs::remove_dir_all(&root).unwrap();
    }

    #[test]
    fn roundtrip_sevenz_chiffre() {
        let root = temp_root("7z-crypt");
        let source_dir = root.join("sources");
        write(&source_dir.join("a.txt"), "contenu secret");
        let archive = root.join("secret.7z");
        let password = "mot-de-passe";

        sevenz_rust::compress_to_path_encrypted(
            &source_dir,
            &archive,
            sevenz_rust::Password::from(password),
        )
        .unwrap();

        // Le listing accepte le mot de passe.
        let entries = list_archive_inner(&archive, Some(password)).unwrap();
        assert!(entries.iter().any(|e| e.path == "a.txt"));

        // Extraction : sans mot de passe ça échoue, avec le bon ça réussit.
        let out = root.join("out");
        fs::create_dir_all(&out).unwrap();
        assert!(extract(&archive, &out, None, None).is_err());

        let out2 = root.join("out2");
        fs::create_dir_all(&out2).unwrap();
        let extracted = extract(&archive, &out2, Some(password), None).unwrap();
        assert_eq!(extracted.files, 1);
        assert_eq!(
            fs::read_to_string(out2.join("a.txt")).unwrap(),
            "contenu secret"
        );

        fs::remove_dir_all(&root).unwrap();
    }

    #[test]
    fn test_integrite_zip_valide() {
        let root = temp_root("test-ok");
        let source_dir = root.join("sources");
        write(&source_dir.join("a.txt"), "contenu A");
        write(&source_dir.join("b.txt"), "contenu B");
        let archive = root.join("ok.zip");
        create_zip_inner(None, None, "", &archive, &[source_dir], None).unwrap();

        let tested = test_archive_inner(None, None, "", &archive, None).unwrap();
        assert_eq!(tested.files, 2);

        fs::remove_dir_all(&root).unwrap();
    }

    #[test]
    fn test_integrite_zip_corrompu_echoue() {
        let root = temp_root("test-ko");
        let source_dir = root.join("sources");
        write(
            &source_dir.join("a.txt"),
            &"contenu compressible ".repeat(64),
        );
        let archive = root.join("ko.zip");
        create_zip_inner(
            None,
            None,
            "",
            &archive,
            std::slice::from_ref(&source_dir),
            None,
        )
        .unwrap();

        // Altère un octet dans la zone de données de la première entrée
        // fichier (les dossiers n'ont pas de données) : deflate cassé ou
        // CRC invalide — la vérification doit échouer.
        let data_start = {
            let file = File::open(&archive).unwrap();
            let mut zip = ZipArchive::new(file).unwrap();
            let mut start = None;
            for index in 0..zip.len() {
                let entry = zip.by_index_raw(index).unwrap();
                if !entry.is_dir() {
                    start = entry.data_start();
                    break;
                }
            }
            start.unwrap()
        };
        let mut bytes = fs::read(&archive).unwrap();
        bytes[(data_start + 5) as usize] ^= 0xff;
        fs::write(&archive, &bytes).unwrap();

        assert!(test_archive_inner(None, None, "", &archive, None).is_err());

        fs::remove_dir_all(&root).unwrap();
    }

    #[test]
    fn extraction_sevenz_cree_les_dossiers_vides() {
        let root = temp_root("sevenz-empty-dir");
        let source_dir = root.join("sources");
        fs::create_dir_all(source_dir.join("vide")).unwrap();
        write(&source_dir.join("a.txt"), "contenu");
        let archive = root.join("test.7z");
        create_sevenz_inner(None, None, "", &archive, &[source_dir], None).unwrap();

        let out = root.join("out");
        fs::create_dir_all(&out).unwrap();
        extract(&archive, &out, None, None).unwrap();
        assert!(out.join("sources/vide").is_dir());

        fs::remove_dir_all(&root).unwrap();
    }

    #[test]
    fn extraction_sevenz_preserve_un_fichier_vide() {
        let root = temp_root("sevenz-empty-file");
        let source_dir = root.join("sources");
        write(&source_dir.join("vide.txt"), "");
        write(&source_dir.join("a.txt"), "contenu");
        let archive = root.join("test.7z");
        create_sevenz_inner(None, None, "", &archive, &[source_dir], None).unwrap();

        let out = root.join("out");
        fs::create_dir_all(&out).unwrap();
        extract(&archive, &out, None, None).unwrap();
        assert!(out.join("sources/vide.txt").is_file());
        assert_eq!(fs::metadata(out.join("sources/vide.txt")).unwrap().len(), 0);

        fs::remove_dir_all(&root).unwrap();
    }

    #[test]
    fn test_integrite_sevenz() {
        let root = temp_root("test-7z");
        let source_dir = root.join("sources");
        write(&source_dir.join("a.txt"), "contenu A");
        let archive = root.join("ok.7z");
        create_sevenz_inner(None, None, "", &archive, &[source_dir], None).unwrap();

        let tested = test_archive_inner(None, None, "", &archive, None).unwrap();
        assert_eq!(tested.files, 1);

        fs::remove_dir_all(&root).unwrap();
    }

    #[test]
    fn test_integrite_annulation() {
        let root = temp_root("test-cancel");
        let source_dir = root.join("sources");
        write(&source_dir.join("a.txt"), "contenu A");
        let archive = root.join("annule.zip");
        create_zip_inner(None, None, "", &archive, &[source_dir], None).unwrap();

        let registry = OperationRegistry::default();
        registry.begin("op-t").unwrap();
        registry.cancel("op-t");
        let error = test_archive_inner(None, Some(&registry), "op-t", &archive, None).unwrap_err();
        assert!(matches!(error, CommandError::Cancelled { .. }));

        fs::remove_dir_all(&root).unwrap();
    }

    #[test]
    fn decoupage_en_volumes_puis_recollement() {
        let root = temp_root("split");
        let source_dir = root.join("sources");
        // Contenu incompressible (hexadécimal pseudo-aléatoire) : davantage
        // de quelques parties, pour couvrir les frontières de découpe.
        let mut x: u64 = 0x9e37_79b9_7f4a_7c15;
        let mut data = String::new();
        for _ in 0..2048 {
            x ^= x << 13;
            x ^= x >> 7;
            x ^= x << 17;
            data.push_str(&format!("{:016x}\n", x));
        }
        write(&source_dir.join("a.txt"), &data);
        let archive = root.join("monarchive.zip");
        create_zip_inner(None, None, "", &archive, &[source_dir], None).unwrap();
        let total = fs::metadata(&archive).unwrap().len();
        let part = 8192u64;
        let expected_parts = (total.div_ceil(part)) as usize;
        assert!(expected_parts >= 3, "archive trop petite pour le test");

        let dest_base = root.join("transfert/monarchive.zip");
        let split = split_archive_inner(None, None, "", &archive, &dest_base, part).unwrap();
        assert_eq!(split.files, expected_parts as u64);
        assert_eq!(split.bytes, total);

        // Les parties existent, la dernière est plus courte.
        for i in 1..=expected_parts {
            let path = volume_part(&dest_base, i as u32);
            assert!(path.is_file(), "partie manquante : {}", path.display());
        }
        let last = fs::metadata(volume_part(&dest_base, expected_parts as u32))
            .unwrap()
            .len();
        let before_last = fs::metadata(volume_part(&dest_base, (expected_parts - 1) as u32))
            .unwrap()
            .len();
        assert_eq!(before_last, part);
        assert_eq!(last, total - part * (expected_parts - 1) as u64);

        // Recollement via .001 : listing et extraction de l'archive
        // réassemblée (partie ouverte directement, comme l'UI le ferait).
        {
            let (path, guard) = resolve_archive_path(&volume_part(&dest_base, 1), None).unwrap();
            let entries = list_archive_inner(&path, None).unwrap();
            drop(guard);
            assert!(entries.iter().any(|e| e.path == "sources/a.txt"));
        }

        let out = root.join("out");
        fs::create_dir_all(&out).unwrap();
        let (path, guard) = resolve_archive_path(&volume_part(&dest_base, 1), None).unwrap();
        let extracted = extract_archive_inner(None, None, "", &path, &out, None, None).unwrap();
        drop(guard);
        assert_eq!(extracted.files, 1);
        assert!(out.join("sources/a.txt").is_file());

        // Ouverture d'une partie autre que .001 : mêmes entrées.
        {
            let (path, guard) = resolve_archive_path(&volume_part(&dest_base, 2), None).unwrap();
            let entries = list_archive_inner(&path, None).unwrap();
            drop(guard);
            assert!(entries.iter().any(|e| e.path == "sources/a.txt"));
        }

        fs::remove_dir_all(&root).unwrap();
    }

    #[test]
    fn decoupage_fichier_vide_conserve_partie_001() {
        let root = temp_root("split-empty");
        let source = root.join("vide.zip");
        write(&source, "");
        let dest_base = root.join("copie.zip");

        let result = split_archive_inner(None, None, "", &source, &dest_base, 10).unwrap();
        assert_eq!(result.files, 1);
        assert_eq!(result.bytes, 0);
        let part = volume_part(&dest_base, 1);
        assert!(part.is_file());
        assert_eq!(fs::metadata(&part).unwrap().len(), 0);

        let (assembled, guard) = resolve_archive_path(&part, None).unwrap();
        let temp_dir = assembled.parent().unwrap().to_path_buf();
        assert!(assembled.is_file());
        drop(guard);
        assert!(!temp_dir.exists());
        fs::remove_dir_all(&root).unwrap();
    }

    #[test]
    fn decoupage_frontiere_exacte_ne_laisse_pas_de_partie_vide() {
        let root = temp_root("split-boundary");
        let source = root.join("source.zip");
        write(&source, "1234");
        let dest_base = root.join("copie.zip");

        let result = split_archive_inner(None, None, "", &source, &dest_base, 4).unwrap();
        assert_eq!(result.files, 1);
        assert!(volume_part(&dest_base, 1).is_file());
        assert!(!volume_part(&dest_base, 2).exists());
        fs::remove_dir_all(&root).unwrap();
    }

    #[test]
    fn recollement_refuse_un_trou_dans_les_volumes() {
        let root = temp_root("split-gap");
        let base = root.join("archive.zip");
        write(&volume_part(&base, 1), "premier");
        write(&volume_part(&base, 3), "orphelin");

        assert!(assemble_volumes(&volume_part(&base, 1), None).is_err());
        assert!(volume_part(&base, 3).is_file());
        fs::remove_dir_all(&root).unwrap();
    }

    #[test]
    fn recollement_refuse_une_partie_demande_absente() {
        let root = temp_root("split-missing-request");
        let base = root.join("archive.zip");
        write(&volume_part(&base, 1), "premier");

        assert!(assemble_volumes(&volume_part(&base, 2), None).is_err());
        fs::create_dir(volume_part(&base, 2)).unwrap();
        assert!(assemble_volumes(&volume_part(&base, 2), None).is_err());
        // Une partie demandée présente ne doit pas masquer un dossier à la
        // place d'une partie suivante.
        assert!(assemble_volumes(&volume_part(&base, 1), None).is_err());
        fs::remove_dir_all(&root).unwrap();
    }

    #[test]
    fn decoupage_refuse_une_base_de_format_different() {
        let root = temp_root("split-format");
        let source = root.join("a.zip");
        write(&source, "contenu");
        let dest_base = root.join("part.7z");

        assert!(split_archive_inner(None, None, "", &source, &dest_base, 10).is_err());
        assert!(!volume_part(&dest_base, 1).exists());
        fs::remove_dir_all(&root).unwrap();
    }

    #[test]
    fn decoupage_refuse_decraser_les_parties() {
        let root = temp_root("split-exists");
        let source = root.join("a.zip");
        write(&source, "contenu A");
        let dest_base = root.join("part.zip");
        split_archive_inner(None, None, "", &source, &dest_base, 100).unwrap();
        let error = split_archive_inner(None, None, "", &source, &dest_base, 100).unwrap_err();
        assert!(error.to_string().contains("existe déjà"));

        fs::remove_dir_all(&root).unwrap();
    }

    #[test]
    fn decoupage_refuse_une_partie_existante_sans_premiere() {
        let root = temp_root("split-exists-later");
        let source = root.join("a.zip");
        write(&source, &"x".repeat(20));
        let dest_base = root.join("part.zip");
        let existing = volume_part(&dest_base, 2);
        write(&existing, "ne pas toucher");

        let error = split_archive_inner(None, None, "", &source, &dest_base, 10).unwrap_err();
        assert!(error.to_string().contains("existe déjà"));
        assert_eq!(fs::read_to_string(&existing).unwrap(), "ne pas toucher");
        assert!(!volume_part(&dest_base, 1).exists());

        fs::remove_dir_all(&root).unwrap();
    }

    #[test]
    fn decoupage_annule_ne_laisse_pas_de_parties() {
        let root = temp_root("split-cancel");
        let source = root.join("a.zip");
        write(&source, &"contenu plus long que la partie\n".repeat(10));
        let dest_base = root.join("part.zip");

        let registry = OperationRegistry::default();
        registry.begin("op-s").unwrap();
        registry.cancel("op-s");
        let error = split_archive_inner(None, Some(&registry), "op-s", &source, &dest_base, 32)
            .unwrap_err();
        assert!(matches!(error, CommandError::Cancelled { .. }));
        assert!(!volume_part(&dest_base, 1).exists());
        assert!(!volume_part(&dest_base, 2).exists());

        fs::remove_dir_all(&root).unwrap();
    }

    #[test]
    fn creation_tar_annulee_ne_laisse_pas_darchive_partielle() {
        let root = temp_root("tar-create-cancel");
        let source_dir = root.join("sources");
        write(&source_dir.join("a.txt"), "contenu A");

        for (variant, extension) in [("targz", "tar.gz"), ("tarzst", "tar.zst")] {
            let archive = root.join(format!("partiel-{variant}.{extension}"));
            let id = format!("op-tar-{variant}");
            let registry = OperationRegistry::default();
            registry.begin(&id).unwrap();
            registry.cancel(&id);
            let error = create_tar_inner(
                None,
                Some(&registry),
                &id,
                &archive,
                std::slice::from_ref(&source_dir),
                variant,
            )
            .unwrap_err();
            assert!(matches!(error, CommandError::Cancelled { .. }));
            assert!(!archive.exists());
            registry.end(&id);
        }

        fs::remove_dir_all(&root).unwrap();
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn creation_tar_preserve_fichiers_creux() {
        let root = temp_root("tar-sparse");
        let source_dir = root.join("sources");
        fs::create_dir_all(&source_dir).unwrap();
        let sparse = source_dir.join("sparse.bin");
        let file = File::create(&sparse).unwrap();
        file.set_len(8 * 1024 * 1024).unwrap();
        drop(file);
        let archive = root.join("sparse.tar.gz");

        create_tar_inner(
            None,
            None,
            "",
            &archive,
            std::slice::from_ref(&source_dir),
            "targz",
        )
        .unwrap();

        let decoder = flate2::read::GzDecoder::new(File::open(&archive).unwrap());
        let mut reader = tar::Archive::new(decoder);
        let mut sparse_found = false;
        for entry in reader.entries().unwrap() {
            let entry = entry.unwrap();
            if entry.header().entry_type().is_gnu_sparse() {
                sparse_found = true;
            }
        }
        assert!(sparse_found, "l'en-tête GNU sparse doit être conservé");

        assert!(list_archive_inner(&archive, None).is_ok());
        assert!(test_archive_inner(None, None, "", &archive, None).is_ok());
        let out = root.join("out");
        fs::create_dir_all(&out).unwrap();
        extract(&archive, &out, None, None).unwrap();
        assert_eq!(
            fs::metadata(out.join("sources/sparse.bin")).unwrap().len(),
            8 * 1024 * 1024
        );

        fs::remove_dir_all(&root).unwrap();
    }

    #[test]
    fn creation_tar_gz_roundtrip() {
        let root = temp_root("tar-gz");
        let source_dir = root.join("sources");
        write(&source_dir.join("a.txt"), "contenu A");
        write(&source_dir.join("sous/b.txt"), "contenu B");
        let archive = root.join("test.tar.gz");

        let created = create_tar_inner(
            None,
            None,
            "",
            &archive,
            std::slice::from_ref(&source_dir),
            "targz",
        )
        .unwrap();
        assert_eq!(created.files, 2);

        let entries = list_archive_inner(&archive, None).unwrap();
        assert!(entries.iter().any(|e| e.path == "sources/a.txt"));

        let out = root.join("out");
        fs::create_dir_all(&out).unwrap();
        let extracted = extract(&archive, &out, None, None).unwrap();
        assert_eq!(extracted.files, 2);
        assert_eq!(
            fs::read_to_string(out.join("sources/a.txt")).unwrap(),
            "contenu A"
        );

        // Test d'intégrité du flux compressé.
        let tested = test_archive_inner(None, None, "", &archive, None).unwrap();
        assert_eq!(tested.files, 2);

        fs::remove_dir_all(&root).unwrap();
    }

    #[test]
    fn creation_tar_zst_roundtrip() {
        let root = temp_root("tar-zst");
        let source_dir = root.join("sources");
        write(&source_dir.join("a.txt"), "contenu A");
        let archive = root.join("test.tar.zst");

        create_tar_inner(
            None,
            None,
            "",
            &archive,
            std::slice::from_ref(&source_dir),
            "tarzst",
        )
        .unwrap();
        let entries = list_archive_inner(&archive, None).unwrap();
        assert!(entries.iter().any(|e| e.path == "sources/a.txt"));

        let out = root.join("out");
        fs::create_dir_all(&out).unwrap();
        extract(&archive, &out, None, None).unwrap();
        assert_eq!(
            fs::read_to_string(out.join("sources/a.txt")).unwrap(),
            "contenu A"
        );

        fs::remove_dir_all(&root).unwrap();
    }

    /// Fabrique un fixture TAR dans l'encodage voulu (tar, tar.xz).
    fn make_tar(path: &Path, entries: &[(&str, &str)], variant: &str) {
        let file = File::create(path).unwrap();
        let mut archive = tar::Builder::new(file);
        for (name, content) in entries {
            let mut header = tar::Header::new_gnu();
            header.set_size(content.len() as u64);
            header.set_mode(0o644);
            header.set_cksum();
            if name.ends_with('/') {
                archive.append_dir(name.trim_end_matches('/'), ".").unwrap();
            } else {
                archive
                    .append_data(&mut header, *name, content.as_bytes())
                    .unwrap();
            }
        }
        archive.finish().unwrap();
        if variant == "plain" {
            return;
        }
        let raw = fs::read(path).unwrap();
        let file = File::create(path).unwrap();
        let mut encoder = xz2::write::XzEncoder::new(file, 6);
        use std::io::Write as _;
        encoder.write_all(&raw).unwrap();
        encoder.finish().unwrap();
    }

    #[test]
    fn lecture_tar_plain_et_xz() {
        let root = temp_root("tar-read");
        let plain = root.join("plain.tar");
        make_tar(
            &plain,
            &[
                ("./", ""),
                ("./a.txt", "contenu A"),
                ("./sous/b.txt", "contenu B"),
            ],
            "plain",
        );
        let entries = list_archive_inner(&plain, None).unwrap();
        // Le préfixe « ./ » est retiré ; l'entrée racine est ignorée.
        assert!(entries.iter().any(|e| !e.is_dir && e.path == "a.txt"));
        assert!(entries.iter().any(|e| !e.is_dir && e.path == "sous/b.txt"));

        let out = root.join("out");
        fs::create_dir_all(&out).unwrap();
        let extracted = extract(&plain, &out, None, None).unwrap();
        assert_eq!(extracted.files, 2);
        assert_eq!(fs::read_to_string(out.join("a.txt")).unwrap(), "contenu A");

        // tar.xz : même contenu via le décodeur xz.
        let xz = root.join("doc.txz");
        make_tar(&xz, &[("note.txt", "contenu xz")], "xz");
        let out2 = root.join("out2");
        fs::create_dir_all(&out2).unwrap();
        extract(&xz, &out2, None, None).unwrap();
        assert_eq!(
            fs::read_to_string(out2.join("note.txt")).unwrap(),
            "contenu xz"
        );

        fs::remove_dir_all(&root).unwrap();
    }

    #[test]
    fn doublons_tar_sont_refuses() {
        let root = temp_root("tar-duplicates");
        let archive = root.join("duplicates.tar");
        make_raw_tar(&archive, &[("a.txt", "A"), ("a.txt", "B")]);

        assert!(list_archive_inner(&archive, None).is_err());
        assert!(test_archive_inner(None, None, "", &archive, None).is_err());
        let out = root.join("out");
        fs::create_dir_all(&out).unwrap();
        assert!(extract(&archive, &out, None, None).is_err());
        assert!(!out.join("a.txt").exists());

        fs::remove_dir_all(&root).unwrap();
    }

    #[test]
    fn doublons_zip_sont_refuses() {
        let root = temp_root("zip-duplicates");
        let archive = root.join("duplicates.zip");
        use base64::Engine as _;
        let bytes = base64::engine::general_purpose::STANDARD
            .decode("UEsDBBQAAAAIAIEwll2LntnTAwAAAAEAAAAFAAAAYS50eHRzBABQSwMEFAAAAAgAgTCWXTHP0EoDAAAAAQAAAAUAAABhLnR4dHMCAFBLAQIUABQAAAAIAIEwll2LntnTAwAAAAEAAAAFAAAAAAAAAAAAAACAAQAAAABhLnR4dFBLAQIUABQAAAAIAIEwll0xz9BKAwAAAAEAAAAFAAAAAAAAAAAAAACAASYAAABhLnR4dFBLBQYAAAAAAgACAGYAAABMAAAAAAA=")
            .unwrap();
        fs::write(&archive, bytes).unwrap();

        assert!(list_archive_inner(&archive, None).is_err());
        assert!(test_archive_inner(None, None, "", &archive, None).is_err());

        fs::remove_dir_all(&root).unwrap();
    }

    #[cfg(windows)]
    #[test]
    fn collisions_casse_tar_sont_refusees() {
        let root = temp_root("tar-case-collision");
        let archive = root.join("case.tar");
        make_raw_tar(&archive, &[("a.txt", "A"), ("A.TXT", "B")]);

        assert!(list_archive_inner(&archive, None).is_err());

        fs::remove_dir_all(&root).unwrap();
    }

    #[test]
    fn types_tar_fichiers_reguliers_sont_acceptes() {
        for entry_type in [
            tar::EntryType::Regular,
            tar::EntryType::GNUSparse,
            tar::EntryType::Continuous,
            tar::EntryType::Directory,
        ] {
            assert!(ensure_tar_entry_supported(entry_type, "entree").is_ok());
        }
        assert!(ensure_tar_entry_supported(tar::EntryType::Symlink, "lien").is_err());
        assert!(ensure_tar_entry_supported(tar::EntryType::Fifo, "fifo").is_err());
    }

    #[test]
    fn normalisation_des_noms_tar() {
        assert_eq!(tar_entry_name("./a.txt").unwrap().as_deref(), Some("a.txt"));
        assert_eq!(tar_entry_name("./").unwrap().as_deref(), None);
        assert_eq!(tar_entry_name(".").unwrap().as_deref(), None);
        assert_eq!(tar_entry_name("").unwrap().as_deref(), None);
        assert_eq!(
            tar_entry_name("sous/b.txt").unwrap().as_deref(),
            Some("sous/b.txt")
        );
        // Les chemins absolus et les traversées sont refusés.
        assert!(tar_entry_name("/a.txt").is_err());
        assert!(tar_entry_name("../evil.txt").is_err());
        assert!(tar_entry_name("C:/evil.txt").is_err());
    }

    /// Fabrique un TAR brut — la crate `tar` refuse d'écrire des noms
    /// malveillants, on doit donc forger les blocs d'en-tête à la main
    /// pour tester la protection zip-slip.
    fn make_raw_tar(path: &Path, entries: &[(&str, &str)]) {
        let mut out: Vec<u8> = Vec::new();
        for (name, content) in entries {
            let mut block = [0u8; 512];
            block[..name.len()].copy_from_slice(name.as_bytes());
            block[100..108].copy_from_slice(b"0000644\0");
            block[108..116].copy_from_slice(b"0000000\0");
            block[116..124].copy_from_slice(b"0000000\0");
            let size = format!("{:011o}\0", content.len());
            block[124..136].copy_from_slice(size.as_bytes());
            block[136..148].copy_from_slice(b"00000000000\0");
            block[148..156].copy_from_slice(b"        ");
            block[156] = b'0'; // fichier régulier
            block[257..263].copy_from_slice(b"ustar\0");
            block[263..265].copy_from_slice(b"00");
            let chksum: u32 = block.iter().map(|&b| b as u32).sum();
            let chksum_field = format!("{:06o}\0 ", chksum);
            block[148..156].copy_from_slice(chksum_field.as_bytes());
            out.extend_from_slice(&block);
            let mut data = content.as_bytes().to_vec();
            let padded = data.len().div_ceil(512) * 512;
            data.resize(padded, 0);
            out.extend_from_slice(&data);
        }
        // Deux blocs de zéros marquent la fin du flux.
        out.extend_from_slice(&[0u8; 1024]);
        fs::write(path, &out).unwrap();
    }

    #[test]
    fn extraction_tar_refuse_les_chemins_malveillants() {
        let root = temp_root("tar-slip");
        let archive = root.join("evil.tar");
        make_raw_tar(&archive, &[("ok.txt", "contenu A"), ("../evil.txt", "mal")]);

        let out = root.join("out");
        fs::create_dir_all(&out).unwrap();
        assert!(extract(&archive, &out, None, None).is_err());
        // Le fichier écrit avant l'entrée malveillante est nettoyé.
        assert!(!out.join("ok.txt").exists());
        assert!(!root.join("evil.txt").exists());

        fs::remove_dir_all(&root).unwrap();
    }

    #[test]
    fn extraction_tar_refuse_un_chemin_absolu() {
        let root = temp_root("tar-absolute");
        let archive = root.join("absolute.tar");
        make_raw_tar(&archive, &[("/absolu.txt", "mal")]);
        let out = root.join("out");
        fs::create_dir_all(&out).unwrap();

        assert!(extract(&archive, &out, None, None).is_err());
        assert!(list_archive_inner(&archive, None).is_err());
        assert!(test_archive_inner(None, None, "", &archive, None).is_err());
        assert!(!out.join("absolu.txt").exists());

        fs::remove_dir_all(&root).unwrap();
    }

    #[test]
    fn test_tar_detecte_un_trailer_corrompu() {
        let root = temp_root("tar-trailer");
        let source_dir = root.join("sources");
        write(&source_dir.join("a.txt"), "contenu");
        let archive = root.join("test.tar.gz");
        create_tar_inner(None, None, "", &archive, &[source_dir], "targz").unwrap();
        let mut bytes = fs::read(&archive).unwrap();
        let last = bytes.len() - 1;
        bytes[last] ^= 0xff;
        fs::write(&archive, bytes).unwrap();

        assert!(test_archive_inner(None, None, "", &archive, None).is_err());
        let out = root.join("out");
        fs::create_dir_all(&out).unwrap();
        assert!(extract(&archive, &out, None, None).is_err());
        assert!(!out.join("sources/a.txt").exists());

        fs::remove_dir_all(&root).unwrap();
    }

    #[test]
    fn apercu_texte_et_refus_des_types_inconnus() {
        let root = temp_root("preview");
        let source_dir = root.join("sources");
        write(&source_dir.join("note.txt"), "bonjour l'aperçu");
        write(&source_dir.join("binaire.bin"), "\u{0}\u{1}");
        let archive = root.join("test.zip");
        create_zip_inner(None, None, "", &archive, &[source_dir], None).unwrap();

        let preview = preview_entry_inner(&archive, "sources/note.txt", None).unwrap();
        assert_eq!(preview.kind, "text");
        assert!(preview.content.contains("bonjour l'aperçu"));

        // Type non prévisualisable : refus clair.
        let error = preview_entry_inner(&archive, "sources/binaire.bin", None).unwrap_err();
        assert!(error.to_string().contains("Aperçu non disponible"));

        fs::remove_dir_all(&root).unwrap();
    }

    #[test]
    fn apercu_exige_un_chemin_complet_non_ambigu() {
        let root = temp_root("preview-ambiguous");
        let archive = root.join("test.zip");
        make_zip(&archive, &[("a/note.txt", "A"), ("b/note.txt", "B")]);

        assert!(preview_entry_inner(&archive, "note.txt", None).is_err());
        let preview = preview_entry_inner(&archive, "b/note.txt", None).unwrap();
        assert_eq!(preview.content, "B");
        fs::remove_dir_all(&root).unwrap();
    }

    #[test]
    fn sha256_connu_est_exact() {
        let root = temp_root("sha");
        let file = root.join("abc.txt");
        write(&file, "abc");
        let (checksum, bytes) = sha256_file(&file).unwrap();
        assert_eq!(
            checksum,
            "ba7816bf8f01cfea414140de5dae2223b00361a396177a9cb410ff61f20015ad"
        );
        assert_eq!(bytes, 3);
        fs::remove_dir_all(&root).unwrap();
    }

    #[test]
    fn creation_sevenz_roundtrip() {
        let root = temp_root("7z-create");
        let source_dir = root.join("sources");
        write(&source_dir.join("a.txt"), "contenu A");
        write(&source_dir.join("sous/b.txt"), "contenu B");
        let archive = root.join("test.7z");

        let created = create_sevenz_inner(
            None,
            None,
            "",
            &archive,
            std::slice::from_ref(&source_dir),
            None,
        )
        .unwrap();
        assert_eq!(created.files, 2);

        // Mêmes noms d'entrées que les ZIP créés (préfixe « sources/ »).
        let entries = list_archive_inner(&archive, None).unwrap();
        let names: Vec<String> = entries.iter().map(|e| e.path.clone()).collect();
        assert!(names.contains(&"sources/a.txt".to_string()));
        assert!(names.contains(&"sources/sous/b.txt".to_string()));

        let out = root.join("out");
        fs::create_dir_all(&out).unwrap();
        let extracted = extract(&archive, &out, None, None).unwrap();
        assert_eq!(extracted.files, 2);
        assert_eq!(
            fs::read_to_string(out.join("sources/a.txt")).unwrap(),
            "contenu A"
        );

        fs::remove_dir_all(&root).unwrap();
    }

    #[test]
    fn creation_sevenz_chiffree() {
        let root = temp_root("7z-create-crypt");
        let source_dir = root.join("sources");
        write(&source_dir.join("a.txt"), "contenu secret");
        let archive = root.join("secret.7z");
        let password = "mot-de-passe-secret";

        create_sevenz_inner(
            None,
            None,
            "",
            &archive,
            std::slice::from_ref(&source_dir),
            Some(password),
        )
        .unwrap();

        // L'en-tête est chiffré : le listing sans mot de passe échoue
        // avec l'erreur typée (différence avec le ZIP AES).
        let error = list_archive_inner(&archive, None)
            .err()
            .expect("le listing sans mot de passe doit échouer");
        assert!(matches!(error, CommandError::PasswordRequired { .. }));

        // Listing avec le bon mot de passe : réussit.
        let entries = list_archive_inner(&archive, Some(password)).unwrap();
        assert!(entries.iter().any(|e| e.path == "sources/a.txt"));

        // Extraction : sans mot de passe et mauvais mot de passe échouent.
        let out = root.join("out");
        fs::create_dir_all(&out).unwrap();
        assert!(matches!(
            extract(&archive, &out, None, None).unwrap_err(),
            CommandError::PasswordRequired { .. }
        ));
        assert!(matches!(
            extract(&archive, &out, Some("mauvais"), None).unwrap_err(),
            CommandError::PasswordRequired { .. }
        ));
        assert!(!out.join("sources/a.txt").exists());

        // Bon mot de passe : round-trip complet.
        let extracted = extract(&archive, &out, Some(password), None).unwrap();
        assert_eq!(extracted.files, 1);
        assert_eq!(
            fs::read_to_string(out.join("sources/a.txt")).unwrap(),
            "contenu secret"
        );

        fs::remove_dir_all(&root).unwrap();
    }

    #[test]
    fn extraction_sevenz_mot_de_passe_contenu_sans_en_tete_chiffre() {
        let root = temp_root("7z-content-password");
        let source_dir = root.join("sources");
        write(&source_dir.join("secret.txt"), "contenu secret");
        let archive = root.join("content.7z");
        let file = File::create(&archive).unwrap();
        let mut writer = sevenz_rust::SevenZWriter::new(file).unwrap();
        writer.set_encrypt_header(false);
        writer.set_content_methods(vec![
            sevenz_rust::AesEncoderOptions::new(sevenz_rust::Password::from("secret")).into(),
            sevenz_rust::SevenZMethod::LZMA2.into(),
        ]);
        let entry = sevenz_rust::SevenZArchiveEntry::from_path(
            source_dir.join("secret.txt"),
            "secret.txt".to_string(),
        );
        writer
            .push_archive_entry(
                entry,
                Some(File::open(source_dir.join("secret.txt")).unwrap()),
            )
            .unwrap();
        let _ = writer.finish().unwrap();

        let out = root.join("out");
        fs::create_dir_all(&out).unwrap();
        let error = extract(&archive, &out, Some("mauvais"), None).unwrap_err();
        assert!(
            matches!(error, CommandError::PasswordRequired { .. }),
            "mauvais mot de passe attendu, obtenu : {error}"
        );
        assert!(!out.join("secret.txt").exists());

        let error = extract(&archive, &out, None, None).unwrap_err();
        assert!(matches!(error, CommandError::PasswordRequired { .. }));
        let extracted = extract(&archive, &out, Some("secret"), None).unwrap();
        assert_eq!(extracted.files, 1);
        assert_eq!(
            fs::read_to_string(out.join("secret.txt")).unwrap(),
            "contenu secret"
        );

        let error = preview_entry_inner(&archive, "secret.txt", Some("mauvais")).unwrap_err();
        assert!(matches!(error, CommandError::PasswordRequired { .. }));
        let preview = preview_entry_inner(&archive, "secret.txt", Some("secret")).unwrap();
        assert_eq!(preview.content, "contenu secret");

        fs::remove_dir_all(&root).unwrap();
    }

    #[test]
    fn extraction_sevenz_corrompu_avec_mot_de_passe_rest_echec_integrite() {
        let root = temp_root("7z-corrupt-password");
        let source_dir = root.join("sources");
        let payload = "PAYLOAD-UNIQUE-123456";
        write(&source_dir.join("secret.txt"), payload);
        let archive = root.join("corrupt.7z");
        let file = File::create(&archive).unwrap();
        let mut writer = sevenz_rust::SevenZWriter::new(file).unwrap();
        writer.set_encrypt_header(false);
        writer.set_content_methods(vec![
            sevenz_rust::AesEncoderOptions::new(sevenz_rust::Password::from("secret")).into(),
            sevenz_rust::SevenZMethod::COPY.into(),
        ]);
        let entry = sevenz_rust::SevenZArchiveEntry::from_path(
            source_dir.join("secret.txt"),
            "secret.txt".to_string(),
        );
        writer
            .push_archive_entry(
                entry,
                Some(File::open(source_dir.join("secret.txt")).unwrap()),
            )
            .unwrap();
        let _ = writer.finish().unwrap();

        let reader =
            sevenz_rust::SevenZReader::open(&archive, sevenz_rust::Password::from("secret"))
                .unwrap();
        // L'en-tête de signature 7z fait 32 octets ; `pack_pos` est relatif
        // à la fin de cet en-tête.
        let offset = 32 + reader.archive().pack_pos() as usize;
        drop(reader);
        let mut bytes = fs::read(&archive).unwrap();
        bytes[offset] ^= 1;
        fs::write(&archive, bytes).unwrap();

        let out = root.join("out");
        fs::create_dir_all(&out).unwrap();
        let error = extract(&archive, &out, Some("secret"), None).unwrap_err();
        assert!(
            matches!(error, CommandError::Failed { .. }),
            "corruption avec le bon mot de passe : {error}"
        );
        let error = test_archive_inner(None, None, "", &archive, Some("secret")).unwrap_err();
        assert!(matches!(error, CommandError::Failed { .. }));
        let error = preview_entry_inner(&archive, "secret.txt", Some("secret")).unwrap_err();
        assert!(matches!(error, CommandError::Failed { .. }));

        fs::remove_dir_all(&root).unwrap();
    }

    #[test]
    fn creation_sevenz_annulee_ne_laisse_pas_darchive_partielle() {
        let root = temp_root("7z-create-cancel");
        let source_dir = root.join("sources");
        write(&source_dir.join("a.txt"), "contenu A");
        let archive = root.join("partiel.7z");

        let registry = OperationRegistry::default();
        registry.begin("op-3").unwrap();
        registry.cancel("op-3");
        let error =
            create_sevenz_inner(None, Some(&registry), "op-3", &archive, &[source_dir], None)
                .unwrap_err();
        assert!(matches!(error, CommandError::Cancelled { .. }));
        assert!(!archive.exists());

        fs::remove_dir_all(&root).unwrap();
    }
}
