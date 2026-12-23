//! The app's platform services on Android: the file system, the codecs, crash recovery and the preferences, as the
//! desktop app has them (`apps/photocraft/src/services.rs`). Files go through [`TabletFiles`].

use std::cell::RefCell;
use std::panic::{AssertUnwindSafe, catch_unwind};
use std::path::{Path, PathBuf};
use std::rc::Rc;
use std::sync::Arc;

use photocraft_doc::Document;
use photocraft_format::RecoveryStore;
use photocraft_ui_egui::jobs_ui::SaveCtl;
use photocraft_ui_egui::{ExportSettings, FileStamp, Recoverable, Services};

use crate::bridge::TabletFiles;

/// The share of a save's progress that encoding fills; writing fills the rest.
const ENCODE_SHARE: f32 = 0.85;

/// Runs `work`; a panic in it is an error naming `what`, and the open documents stay.
fn guard<T>(what: &str, work: impl FnOnce() -> Result<T, String>) -> Result<T, String> {
    catch_unwind(AssertUnwindSafe(work)).unwrap_or_else(|_| Err(format!("{what} failed with an internal error; your open documents are unchanged")))
}

fn write_atomic(path: &Path, bytes: &[u8]) -> Result<(), String> {
    photocraft_format::atomic_write(path, bytes).map_err(|error| error.to_string())
}

/// Encodes `doc` and writes it to `path`, on a worker thread. Cancelling while it encodes leaves the file as it was.
fn save_file(doc: &Document, path: &str, settings: &ExportSettings, ctl: &SaveCtl) -> Result<Vec<String>, String> {
    ctl.progress(0.0, "Encoding");
    let options = settings.io_options();
    let cancelled = || ctl.check().is_err();
    let progress = |done: f32| ctl.progress(done * ENCODE_SHARE, "");
    let interrupt = photocraft_raster::Interrupt::new(&cancelled, &progress);
    let result = guard("Save", || photocraft_io::encode_with(doc, path, &options, &interrupt).map_err(|error| error.to_string()))?;
    ctl.commit()?;
    ctl.progress(ENCODE_SHARE, "Writing");
    let writing = |done: f32| ctl.progress(ENCODE_SHARE + (0.99 - ENCODE_SHARE) * done, "");
    let target = Path::new(path);
    match &result.encoded {
        photocraft_io::Encoded::Bytes(bytes) => photocraft_format::atomic_write_progress(target, bytes, &writing),
        encoded @ photocraft_io::Encoded::Psd(_) => {
            // Only the progress bar's scale.
            let length = encoded.encoded_len().unwrap_or(0);
            photocraft_format::atomic_write_stream_progress(target, length, &writing, &mut |out| encoded.write_to(out))
        }
    }
    .map_err(|error| error.to_string())?;
    ctl.progress(1.0, "");
    Ok(result.warnings)
}

fn same_file(a: &Path, b: &Path) -> bool {
    use std::os::unix::fs::MetadataExt as _;
    match (std::fs::metadata(a), std::fs::metadata(b)) {
        (Ok(a), Ok(b)) => a.dev() == b.dev() && a.ino() == b.ino(),
        _ => false,
    }
}

type SharedRecovery = Rc<RefCell<RecoveryStore>>;

/// Runs `work` on the recovery store. The services never call each other, so it is never borrowed twice.
fn with_store<R>(store: &SharedRecovery, work: impl FnOnce(&mut RecoveryStore) -> R) -> Result<R, String> {
    let mut store = store.try_borrow_mut().map_err(|_| "crash recovery is busy".to_string())?;
    Ok(work(&mut store))
}

/// Crash recovery: autosaves in `dir`. Android ends apps in the background without a word, so they matter more here than
/// on a desktop; the shell autosaves whenever the app loses the screen.
fn recovery(dir: PathBuf) -> Services {
    let store: SharedRecovery = Rc::new(RefCell::new(RecoveryStore::new(dir.clone())));
    let shared = || store.clone();
    let (saves, results, flushes, discards, adopts) = (shared(), shared(), shared(), shared(), shared());
    Services {
        autosave: Some(Box::new(move |doc: &Arc<Document>, revision: u64, path: Option<&str>| {
            with_store(&saves, |store| store.autosave_checked(doc, revision, path.map(str::to_string)))?
        })),
        autosave_results: Some(Box::new(move || with_store(&results, |store| store.take_completed()).unwrap_or_default())),
        flush_autosaves: Some(Box::new(move || with_store(&flushes, RecoveryStore::flush).unwrap_or_default())),
        discard_autosave: Some(Box::new(move |id: u64| {
            let _ = with_store(&discards, |store| store.discard(id));
        })),
        recover: Some(Box::new(move || {
            photocraft_format::list_recovery(&dir)
                .into_iter()
                .map(|entry| Recoverable {
                    key: entry.info.key.clone(),
                    name: entry.info.document_name.clone(),
                    path: entry.info.original_path.clone(),
                    load: Box::new(move || photocraft_format::recover(&entry).map_err(|error| error.to_string())),
                })
                .collect()
        })),
        adopt_autosave: Some(Box::new(move |id: u64, key: &str| {
            let _ = with_store(&adopts, |store| store.adopt(id, key));
        })),
        ..Default::default()
    }
}

fn load_text(path: &Path, most: usize) -> Option<String> {
    let size = std::fs::metadata(path).ok()?.len();
    if size > most as u64 {
        return None;
    }
    std::fs::read_to_string(path).ok()
}

/// Every service. `private` is the app's internal folder: preferences, presets and recovery files.
pub(crate) fn services(private: &Path, files: &Arc<TabletFiles>) -> Services {
    let (saved, written, exported, links) = (files.clone(), files.clone(), files.clone(), files.clone());
    let memo = private.join("gpu-compositor.json");
    let memo_to_save = memo.clone();
    let most = photocraft_ui_egui::gpu_memo::MAX_GPU_MEMO_BYTES;
    Services {
        settings: Some(craft::settings::SettingsStore::open_with(photocraft_engine::prefs::store_options(Some(private)))),
        files: Some(files.clone()),
        import: Some(Box::new(|name: &str, bytes: &[u8], options: &photocraft_io::ImportOptions| {
            guard("Open", || {
                photocraft_io::import_with_options(name, bytes, options)
                    .map(|result| (result.document, result.warnings))
                    .map_err(|error| error.to_string())
            })
        })),
        export: Some(Box::new(|doc: &Document, path: &str, settings: &ExportSettings| {
            guard("Export", || {
                photocraft_io::export(doc, path, &settings.io_options()).map(|result| (result.bytes, result.warnings)).map_err(|error| error.to_string())
            })
        })),
        save_file: Some(Arc::new(move |doc: &Document, path: &str, settings: &ExportSettings, ctl: &SaveCtl| {
            let warnings = save_file(doc, path, settings, ctl)?;
            saved.publish(Path::new(path));
            Ok(warnings)
        })),
        write: Some(Box::new(move |path: &str, bytes: &[u8]| {
            write_atomic(Path::new(path), bytes)?;
            written.publish(Path::new(path));
            Ok(())
        })),
        write_new: Some(Box::new(move |path: &str, bytes: &[u8]| {
            photocraft_format::write_export_noreplace(Path::new(path), bytes).map_err(|error| format!("{path}: {error}"))?;
            exported.publish(Path::new(path));
            Ok(())
        })),
        file_stamp: Some(Box::new(|path: &str| {
            let meta = std::fs::metadata(path).ok()?;
            Some(FileStamp { len: meta.len(), modified: meta.modified().ok() })
        })),
        same_file: Some(Box::new(|a: &str, b: &str| same_file(Path::new(a), Path::new(b)))),
        open_url: Some(Box::new(move |url: &str| links.open_url(url))),
        load_gpu_memo: Some(Box::new(move || load_text(&memo, most))),
        save_gpu_memo: Some(Box::new(move |text: &str| {
            if text.len() > most {
                return Err("GPU compositor memo is too large".into());
            }
            write_atomic(&memo_to_save, text.as_bytes())
        })),
        shader_compiler: Some(String::new()),
        append_text: Some(Box::new(|path: &str, text: &str| {
            use std::io::Write as _;
            let mut file = std::fs::OpenOptions::new().create(true).append(true).open(path).map_err(|error| error.to_string())?;
            file.write_all(text.as_bytes()).map_err(|error| error.to_string())
        })),
        preset_store: Some(photocraft_engine::preset_store::open_dir_async(private.join("Presets"))),
        ..recovery(private.join("Recovery"))
    }
}
