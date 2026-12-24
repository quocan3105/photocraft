//! The file service on Android. The app works on real paths in its own files folder, as on the desktop; `MainActivity`
//! shows the system document picker and copies between that folder and the documents picked. The two meet in files, so
//! neither needs JNI:
//!
//! - `.pick_open` holds `<ticket>`, then `one` or `many`; `.pick_save` holds `<ticket>`, a name and an extension.
//! - `Inbox/*.delivery` is an answer: `open <ticket>`, `save <ticket>` or `intent 0` (another app opened files with this
//!   one), then a path a line, or `!` and a reason. No path and no reason is a cancelled picker.
//! - `Outbox/*.request` asks for something without an answer: `publish` and a path copies a saved file to the document
//!   it stands for (or to Download/), `url` opens a link.
//!
//! Every file is written under another name and renamed, so neither side reads half of one.

use std::collections::VecDeque;
use std::io::Write as _;
use std::path::{Path, PathBuf};
use std::sync::{Mutex, MutexGuard, PoisonError};
use std::time::{SystemTime, UNIX_EPOCH};

use craft::host::{FileError, Files, PendingPick, PickId, PickKind, PickRequest, Picked, WriteIntent};

/// The file service the app's host answers picks with.
pub(crate) struct TabletFiles {
    /// The app's external files folder, shared with `MainActivity`.
    root: PathBuf,
    /// This run's first ticket. Tickets count on from the clock, so an answer to an earlier run's picker (Android may
    /// end the app while the picker covers it) is told from this run's.
    first: u64,
    state: Mutex<State>,
}

struct State {
    next: u64,
    /// Files this run has written into `Outbox/`.
    sent: u64,
    /// Picks without an answer, oldest first.
    waiting: VecDeque<Waiting>,
    /// The oldest waiting pick has been handed to `MainActivity`.
    shown: bool,
    answered: Vec<(PickId, Picked)>,
}

struct Waiting {
    id: PickId,
    request: PickRequest,
    /// What [`Files::save`] writes to the path picked.
    bytes: Option<Vec<u8>>,
}

/// One answer from `MainActivity`.
#[derive(Debug, PartialEq, Eq)]
struct Delivery {
    kind: Kind,
    ticket: u64,
    paths: Vec<PathBuf>,
    error: Option<String>,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Kind {
    Open,
    Save,
    Intent,
}

impl Delivery {
    fn parse(text: &str) -> Option<Self> {
        let mut lines = text.lines();
        let (kind, ticket) = lines.next()?.split_once(' ')?;
        let kind = match kind {
            "open" => Kind::Open,
            "save" => Kind::Save,
            "intent" => Kind::Intent,
            _ => return None,
        };
        let mut delivery = Self { kind, ticket: ticket.trim().parse().ok()?, paths: Vec::new(), error: None };
        for line in lines.filter(|line| !line.is_empty()) {
            match line.strip_prefix('!') {
                Some(reason) => delivery.error = Some(reason.to_owned()),
                None => delivery.paths.push(PathBuf::from(line)),
            }
        }
        Some(delivery)
    }
}

impl TabletFiles {
    /// The service over `root`, with the folders it needs.
    pub(crate) fn new(root: PathBuf) -> Self {
        for folder in ["Documents", "Exports", "Inbox", "Outbox"] {
            if let Err(error) = std::fs::create_dir_all(root.join(folder)) {
                log::error!("could not make {folder}: {error}");
            }
        }
        let first = SystemTime::now().duration_since(UNIX_EPOCH).map_or(1, |d| u64::try_from(d.as_millis()).unwrap_or(1));
        Self { root, first, state: Mutex::new(State { next: first, sent: 0, waiting: VecDeque::new(), shown: false, answered: Vec::new() }) }
    }

    fn state(&self) -> MutexGuard<'_, State> {
        self.state.lock().unwrap_or_else(PoisonError::into_inner)
    }

    /// Asks for the system picker, to open files as documents ([`Self::collect`] returns them). Used by the tablet bar,
    /// whose files belong to no request of the app.
    #[cfg(target_os = "android")]
    pub(crate) fn open_documents(&self) {
        if self.picking() {
            return;
        }
        // A ticket no request holds, from before this run: its files open as documents.
        if let Err(error) = self.leave(&self.root.join(".pick_open"), "0\nmany\n") {
            log::error!("could not ask for the file picker: {error}");
        }
    }

    /// Whether a system picker of this service has yet to answer.
    #[cfg(target_os = "android")]
    pub(crate) fn picking(&self) -> bool {
        self.state().shown
    }

    /// Takes in the answers left since the last call. Returns the files to open as documents: those other apps sent, and
    /// those picked for a request that no longer exists.
    pub(crate) fn collect(&self) -> Vec<PathBuf> {
        let mut found: Vec<PathBuf> = std::fs::read_dir(self.root.join("Inbox"))
            .map(|entries| entries.filter_map(|entry| entry.ok().map(|entry| entry.path())).collect())
            .unwrap_or_default();
        found.retain(|path| path.extension().is_some_and(|extension| extension == "delivery"));
        found.sort();
        let mut open = Vec::new();
        for path in found {
            let text = std::fs::read_to_string(&path);
            if let Err(error) = std::fs::remove_file(&path) {
                // It would be answered again on every frame.
                log::error!("could not remove {}: {error}", path.display());
                continue;
            }
            match text.ok().as_deref().and_then(Delivery::parse) {
                Some(delivery) => self.deliver(delivery, &mut open),
                None => log::warn!("{} is not an answer", path.display()),
            }
        }
        open
    }

    fn deliver(&self, delivery: Delivery, open: &mut Vec<PathBuf>) {
        let mut state = self.state();
        let at = state.waiting.iter().position(|waiting| waiting.id.0 == delivery.ticket && delivery.kind != Kind::Intent);
        let Some(waiting) = at.and_then(|at| state.waiting.remove(at)) else {
            // A pick this run gave up on stays given up; a saved document needs the document it was for.
            if delivery.kind == Kind::Intent || (delivery.kind == Kind::Open && delivery.ticket < self.first) {
                open.extend(delivery.paths);
            }
            return;
        };
        state.shown = false;
        let picked = match (delivery.paths.is_empty(), delivery.error) {
            (true, Some(reason)) => Picked::Failed(reason),
            (true, None) => Picked::Cancelled,
            (false, _) if waiting.request.kind != PickKind::Save => Picked::Paths(delivery.paths),
            (false, _) => {
                let path = delivery.paths.into_iter().next().unwrap_or_default();
                match waiting.bytes.map(|bytes| replace(&path, &bytes)) {
                    Some(Err(error)) => Picked::Failed(error.to_string()),
                    written => {
                        if written.is_some() {
                            self.publish_with(&mut state, &path);
                        }
                        Picked::Saved { path, file_type: None }
                    }
                }
            }
        };
        state.answered.push((waiting.id, picked));
        self.show_next(&mut state);
    }

    /// Hands the oldest waiting pick to `MainActivity`, unless one is on screen.
    fn show_next(&self, state: &mut State) {
        while !state.shown {
            let Some(waiting) = state.waiting.front() else { return };
            let (id, request) = (waiting.id, &waiting.request);
            let asked = if request.kind == PickKind::Save {
                let (name, extension) = suggestion(request);
                self.leave(&self.root.join(".pick_save"), &format!("{}\n{name}\n{extension}\n", id.0))
            } else {
                let count = if request.kind == PickKind::OpenMany { "many" } else { "one" };
                self.leave(&self.root.join(".pick_open"), &format!("{}\n{count}\n", id.0))
            };
            match asked {
                Ok(()) => state.shown = true,
                Err(error) => {
                    state.waiting.pop_front();
                    state.answered.push((id, Picked::Unavailable(error.to_string())));
                }
            }
        }
    }

    /// Writes `text` to `path`, whole or not at all.
    fn leave(&self, path: &Path, text: &str) -> std::io::Result<()> {
        replace(path, text.as_bytes())
    }

    fn ask(&self, state: &mut State, text: &str) {
        state.sent += 1;
        let name = format!("{:015}-{:06}.request", self.first, state.sent);
        if let Err(error) = self.leave(&self.root.join("Outbox").join(name), text) {
            log::error!("could not reach the Android side: {error}");
        }
    }

    fn publish_with(&self, state: &mut State, path: &Path) {
        // Preferences, presets and recovery files are the app's own.
        if ["Documents", "Exports"].iter().any(|folder| path.starts_with(self.root.join(folder))) {
            self.ask(state, &format!("publish\n{}\n", path.display()));
        }
    }

    /// Has the file just written at `path` copied to where the user can reach it.
    pub(crate) fn publish(&self, path: &Path) {
        self.publish_with(&mut self.state(), path);
    }

    /// Opens `url` in the browser.
    #[cfg(target_os = "android")]
    pub(crate) fn open_url(&self, url: &str) -> Result<(), String> {
        if url.contains('\n') {
            return Err("not a link".into());
        }
        self.ask(&mut self.state(), &format!("url\n{url}\n"));
        Ok(())
    }

    /// Where a folder pick lands. The system picker gives folders no path, so folders of files written go to `Exports/`,
    /// which `MainActivity` copies to Download/, and folders of files read are the documents opened here.
    fn folder_for(&self, purpose: &str) -> PathBuf {
        self.root.join(if matches!(purpose, "hdr-sources" | "lensBatch") { "Documents" } else { "Exports" })
    }

    fn queue(&self, request: PickRequest, bytes: Option<Vec<u8>>) -> PickId {
        let mut state = self.state();
        state.next += 1;
        let id = PickId(state.next);
        if request.kind == PickKind::Folder {
            let folder = self.folder_for(&request.purpose);
            state.answered.push((id, Picked::Paths(vec![folder])));
        } else {
            state.waiting.push_back(Waiting { id, request, bytes });
            self.show_next(&mut state);
        }
        id
    }
}

/// The name and extension a Save picker starts with.
fn suggestion(request: &PickRequest) -> (String, String) {
    let extension = request
        .suggested_extension
        .clone()
        .or_else(|| request.filters.iter().flat_map(|filter| &filter.extensions).find(|extension| *extension != "*").cloned())
        .unwrap_or_default();
    let mut name = request.file_name.as_deref().unwrap_or("untitled").replace(['\n', '\r'], " ");
    if Path::new(&name).extension().is_none() && !extension.is_empty() {
        name = format!("{name}.{extension}");
    }
    (name, extension)
}

/// Writes `bytes` beside `path`, then puts them in its place.
fn replace(path: &Path, bytes: &[u8]) -> std::io::Result<()> {
    let name = path.file_name().unwrap_or_default().to_string_lossy();
    let part = path.with_file_name(format!(".{name}.part"));
    let written = std::fs::File::create(&part)
        .and_then(|mut file| {
            file.write_all(bytes)?;
            file.sync_all()
        })
        .and_then(|()| std::fs::rename(&part, path));
    if written.is_err() {
        let _ = std::fs::remove_file(&part);
    }
    written
}

fn at_path(error: std::io::Error, path: &Path) -> FileError {
    match FileError::from(error) {
        FileError::NotFound(_) => FileError::NotFound(path.to_owned()),
        FileError::PermissionDenied(_) => FileError::PermissionDenied(path.to_owned()),
        other => other,
    }
}

impl Files for TabletFiles {
    fn pick(&self, request: PickRequest) -> PickId {
        self.queue(request, None)
    }

    fn take_answer(&self, id: PickId) -> Option<Picked> {
        let mut state = self.state();
        let at = state.answered.iter().position(|(answered, _)| *answered == id)?;
        Some(state.answered.remove(at).1)
    }

    fn forget(&self, id: PickId) {
        let mut state = self.state();
        state.answered.retain(|(answered, _)| *answered != id);
        if state.waiting.front().is_some_and(|waiting| waiting.id == id) {
            state.shown = false;
        }
        state.waiting.retain(|waiting| waiting.id != id);
        self.show_next(&mut state);
    }

    fn pending_pick(&self) -> Option<PendingPick> {
        self.state().waiting.front().map(|waiting| PendingPick { request: waiting.request.clone(), sheet: false })
    }

    fn read(&self, path: &Path) -> Result<Vec<u8>, FileError> {
        std::fs::read(path).map_err(|error| at_path(error, path))
    }

    fn write(&self, path: &Path, bytes: &[u8], _intent: WriteIntent) -> Result<bool, FileError> {
        replace(path, bytes).map_err(|error| at_path(error, path))?;
        self.publish(path);
        Ok(false)
    }

    fn exists(&self, path: &Path) -> bool {
        path.exists()
    }

    fn last_folder(&self, _purpose: &str) -> Option<PathBuf> {
        None
    }

    fn save(&self, request: PickRequest, bytes: Vec<u8>) -> PickId {
        self.queue(request, Some(bytes))
    }

    fn can_pick(&self) -> bool {
        true
    }

    fn browser_saves(&self) -> bool {
        false
    }
}

#[cfg(test)]
#[allow(clippy::unwrap_used, clippy::expect_used)]
mod tests {
    use super::*;

    struct Folder(PathBuf);

    impl Folder {
        fn new(name: &str) -> Self {
            let path = std::env::temp_dir().join(format!("craft-bridge-{name}-{}", std::process::id()));
            let _ = std::fs::remove_dir_all(&path);
            Self(path)
        }

        /// The first line of a request file: the ticket `MainActivity` answers with. Taken, as it takes it.
        fn asked(&self, file: &str) -> String {
            let path = self.0.join(file);
            let text = std::fs::read_to_string(&path).unwrap();
            std::fs::remove_file(path).unwrap();
            text.lines().next().unwrap().to_owned()
        }

        fn answer(&self, text: &str) {
            std::fs::write(self.0.join("Inbox/1.delivery"), text).unwrap();
        }

        fn requests(&self) -> Vec<String> {
            let mut paths: Vec<_> = std::fs::read_dir(self.0.join("Outbox")).unwrap().map(|entry| entry.unwrap().path()).collect();
            paths.sort();
            paths.iter().map(|path| std::fs::read_to_string(path).unwrap()).collect()
        }
    }

    impl Drop for Folder {
        fn drop(&mut self) {
            let _ = std::fs::remove_dir_all(&self.0);
        }
    }

    #[test]
    fn a_pick_gets_the_paths_the_picker_answered() {
        let folder = Folder::new("open");
        let files = TabletFiles::new(folder.0.clone());
        let id = files.pick(PickRequest::open("document"));
        let ticket = folder.asked(".pick_open");
        assert!(files.collect().is_empty());
        assert_eq!(files.take_answer(id), None);

        folder.answer(&format!("open {ticket}\n/a b/é.psd\n"));
        assert!(files.collect().is_empty(), "the app asked for these, the shell opens nothing");
        assert_eq!(files.take_answer(id), Some(Picked::Paths(vec![PathBuf::from("/a b/é.psd")])));
        assert!(files.pending_pick().is_none());
    }

    #[test]
    fn an_empty_answer_is_a_cancelled_pick_and_the_next_one_shows() {
        let folder = Folder::new("cancel");
        let files = TabletFiles::new(folder.0.clone());
        let first = files.pick(PickRequest::open("document"));
        let second = files.pick(PickRequest::save("document").file_name("Poster").suggested_extension("psd"));
        let ticket = folder.asked(".pick_open");
        assert!(!folder.0.join(".pick_save").exists(), "one picker at a time");

        folder.answer(&format!("open {ticket}\n"));
        files.collect();
        assert_eq!(files.take_answer(first), Some(Picked::Cancelled));
        assert_eq!(std::fs::read_to_string(folder.0.join(".pick_save")).unwrap(), format!("{}\nPoster.psd\npsd\n", second.0));
    }

    #[test]
    fn a_save_is_written_and_copied_out() {
        let folder = Folder::new("save");
        let files = TabletFiles::new(folder.0.clone());
        let id = files.save(PickRequest::save("export").file_name("a.png"), b"pixels".to_vec());
        let target = folder.0.join("Documents").join("a.png");
        folder.answer(&format!("save {}\n{}\n", id.0, target.display()));
        files.collect();
        assert_eq!(files.take_answer(id), Some(Picked::Saved { path: target.clone(), file_type: None }));
        assert_eq!(std::fs::read(&target).unwrap(), b"pixels");
        assert_eq!(folder.requests(), [format!("publish\n{}\n", target.display())]);

        // The app's own files stay inside it.
        files.publish(&folder.0.join("preferences.toml"));
        assert_eq!(folder.requests().len(), 1);
    }

    #[test]
    fn files_with_no_request_open_as_documents_unless_this_run_gave_them_up() {
        let folder = Folder::new("stray");
        let files = TabletFiles::new(folder.0.clone());
        folder.answer("intent 0\n/shared.jpg\n");
        assert_eq!(files.collect(), [PathBuf::from("/shared.jpg")]);
        // Android ended the app while its picker was on screen, and started it again for the answer.
        folder.answer("open 12\n/picked.psd\n");
        assert_eq!(files.collect(), [PathBuf::from("/picked.psd")]);

        let id = files.pick(PickRequest::open("swatches"));
        files.forget(id);
        folder.answer(&format!("open {}\n/late.aco\n", id.0));
        assert!(files.collect().is_empty());
        assert_eq!(files.take_answer(id), None);
    }

    #[test]
    fn a_failed_copy_is_reported_with_its_reason() {
        let folder = Folder::new("failed");
        let files = TabletFiles::new(folder.0.clone());
        let id = files.pick(PickRequest::open("document"));
        folder.answer(&format!("open {}\n!no space left\n", id.0));
        files.collect();
        assert_eq!(files.take_answer(id), Some(Picked::Failed("no space left".into())));
        assert_eq!(Delivery::parse("nonsense"), None);
    }
}
