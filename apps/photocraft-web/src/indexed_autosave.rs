//! IndexedDB autosave & crash recovery for PhotoCraft Web on iPad Pro 2020 (Safari JetSam protection).
//!
//! Stores the latest dirty document as a `.pcraft` Blob in a dedicated IndexedDB (`photocraft.autosave`,
//! version 1) so preset storage and autosave never block each other. Startup only reads tiny metadata
//! (name + byte size) so opening the page never spikes RAM; full bytes are only read if the user clicks
//! "Khôi phục" and pushed straight into `Services::inbox`.

/// Maximum autosave snapshot size stored in IndexedDB (48 MiB) to stay safe within iPadOS Safari quota.
pub(crate) const MAX_SNAPSHOT_BYTES: usize = 48 * 1024 * 1024;
/// Debounce delay after the last edit before autosaving while idle (ms).
pub(crate) const DEBOUNCE_MS: f64 = 4_000.0;
/// Maximum interval between forced autosaves while a document remains continuously dirty (ms).
pub(crate) const FORCE_SAVE_MS: f64 = 30_000.0;

/// Metadata summary of a crash-recovery snapshot waiting in IndexedDB.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct SavedSummary {
    pub(crate) name: String,
    pub(crate) bytes_len: usize,
}

/// Pure scheduling state machine for non-blocking autosave timing (unit-tested natively).
#[derive(Clone, Debug, Default)]
pub(crate) struct AutosaveSchedule {
    last_observed_key: Option<(u64, u64)>,
    last_saved_key: Option<(u64, u64)>,
    first_dirty_ms: f64,
    last_edit_ms: f64,
    in_flight: bool,
}

impl AutosaveSchedule {
    /// Observe the currently active document `(doc_id, tracked_rev)` and return `true` when it is
    /// time to serialize and persist a recovery snapshot.
    pub(crate) fn poll(&mut self, key: Option<(u64, u64)>, has_unsaved: bool, now_ms: f64, force_now: bool) -> bool {
        if self.in_flight || !has_unsaved {
            return false;
        }
        let Some(key) = key else { return false };
        if self.last_saved_key == Some(key) {
            return false;
        }
        if self.last_observed_key != Some(key) {
            self.last_observed_key = Some(key);
            self.last_edit_ms = now_ms;
        }
        if self.first_dirty_ms == 0.0 {
            self.first_dirty_ms = now_ms;
        }
        if force_now {
            return true;
        }
        let since_edit = now_ms - self.last_edit_ms;
        let since_dirty = now_ms - self.first_dirty_ms;
        since_edit >= DEBOUNCE_MS || since_dirty >= FORCE_SAVE_MS
    }

    pub(crate) fn begin(&mut self, key: (u64, u64), _now_ms: f64) {
        self.in_flight = true;
        self.last_saved_key = Some(key);
        self.first_dirty_ms = 0.0;
    }

    pub(crate) fn finish(&mut self, ok: bool) {
        self.in_flight = false;
        if !ok {
            self.last_saved_key = None;
        }
    }

    pub(crate) fn reset(&mut self) {
        self.last_observed_key = None;
        self.last_saved_key = None;
        self.first_dirty_ms = 0.0;
        self.last_edit_ms = 0.0;
    }
}

/// Normalize a document name so restored files open cleanly as `.pcraft`.
pub(crate) fn recovery_filename(name: &str) -> String {
    let trimmed = name.trim();
    let stem = if trimmed.is_empty() { "Untitled" } else { trimmed };
    if stem.to_ascii_lowercase().ends_with(".pcraft") {
        stem.to_string()
    } else {
        format!("{stem}.pcraft")
    }
}

#[cfg(target_arch = "wasm32")]
mod idb {
    use js_sys::{Array, Object, Promise, Reflect, Uint8Array};
    use wasm_bindgen::{JsCast, JsValue, closure::Closure};
    use wasm_bindgen_futures::JsFuture;
    use web_sys::{Blob, BlobPropertyBag, Event, EventTarget, IdbDatabase, IdbRequest, IdbTransactionMode};

    use super::{MAX_SNAPSHOT_BYTES, SavedSummary};

    const DB_NAME: &str = "photocraft.autosave";
    const STORE: &str = "snapshots";
    const KEY: &str = "latest";
    const TIMEOUT_MS: f64 = 5_000.0;

    fn js_err(e: JsValue) -> String {
        if let Some(ex) = e.dyn_ref::<web_sys::DomException>() {
            format!("{}: {}", ex.name(), ex.message())
        } else {
            e.as_string().unwrap_or_else(|| format!("{e:?}"))
        }
    }

    type Listener = (EventTarget, &'static str, Closure<dyn FnMut(Event)>);
    struct Listeners(Vec<Listener>);
    impl Listeners {
        fn new() -> Self {
            Self(Vec::new())
        }
        fn add(&mut self, target: &EventTarget, name: &'static str, f: impl FnMut(Event) + 'static) -> Result<(), JsValue> {
            let cb = Closure::<dyn FnMut(Event)>::new(f);
            target.add_event_listener_with_callback(name, cb.as_ref().unchecked_ref())?;
            self.0.push((target.clone(), name, cb));
            Ok(())
        }
    }
    impl Drop for Listeners {
        fn drop(&mut self) {
            for (target, name, cb) in &self.0 {
                let _ = target.remove_event_listener_with_callback(name, cb.as_ref().unchecked_ref());
            }
        }
    }

    async fn await_request(req: &IdbRequest, timeout_ms: f64) -> Result<JsValue, String> {
        let mut listeners = Listeners::new();
        let promise = Promise::new(&mut |resolve, reject| {
            let r_ok = req.clone();
            let r_err = reject.clone();
            if let Err(e) = listeners.add(req, "success", move |_| match r_ok.result() {
                Ok(v) => {
                    let _ = resolve.call1(&JsValue::NULL, &v);
                }
                Err(e) => {
                    let _ = r_err.call1(&JsValue::NULL, &e);
                }
            }) {
                let _ = reject.call1(&JsValue::NULL, &e);
            }
            let r_fail = req.clone();
            let r_err2 = reject.clone();
            if let Err(e) = listeners.add(req, "error", move |_| {
                let err = r_fail.error().ok().flatten().map(JsValue::from).unwrap_or_else(|| JsValue::from_str("IDB error"));
                let _ = r_err2.call1(&JsValue::NULL, &err);
            }) {
                let _ = reject.call1(&JsValue::NULL, &e);
            }
        });
        let window = web_sys::window().ok_or("no window")?;
        let mut timer = None;
        let mut cb_slot = None;
        let timeout = Promise::new(&mut |_, reject| {
            let cb = Closure::<dyn FnMut()>::new(move || {
                let _ = reject.call1(&JsValue::NULL, &JsValue::from_str("autosave IDB timeout"));
            });
            timer = Some(window.set_timeout_with_callback_and_timeout_and_arguments_0(cb.as_ref().unchecked_ref(), timeout_ms as i32));
            cb_slot = Some(cb);
        });
        let id = timer.ok_or("timer failed")?.map_err(js_err)?;
        let out = JsFuture::from(Promise::race(&Array::of2(&promise, &timeout))).await.map_err(js_err);
        window.clear_timeout_with_handle(id);
        drop(cb_slot);
        drop(listeners);
        out
    }

    pub(crate) async fn open_and_probe() -> Result<(IdbDatabase, Option<SavedSummary>), String> {
        let factory = web_sys::window().ok_or("no window")?.indexed_db().map_err(js_err)?.ok_or("IndexedDB unavailable")?;
        let req = factory.open_with_u32(DB_NAME, 1).map_err(js_err)?;
        let mut upgrade = Listeners::new();
        let req_u = req.clone();
        upgrade
            .add(&req, "upgradeneeded", move |_| {
                if let Ok(db) = req_u.result().and_then(|v| v.dyn_into::<IdbDatabase>())
                    && req_u.transaction().is_some_and(|tx| tx.object_store(STORE).is_err())
                {
                    let _ = db.create_object_store(STORE);
                }
            })
            .map_err(js_err)?;
        let val = await_request(&req, TIMEOUT_MS).await?;
        drop(upgrade);
        let db: IdbDatabase = val.dyn_into().map_err(|_| "not an IdbDatabase")?;
        let tx = db.transaction_with_str_and_mode(STORE, IdbTransactionMode::Readonly).map_err(js_err)?;
        let store = tx.object_store(STORE).map_err(js_err)?;
        let get = store.get(&JsValue::from_str(KEY)).map_err(js_err)?;
        let rec = await_request(&get, TIMEOUT_MS).await?;
        if rec.is_null() || rec.is_undefined() {
            return Ok((db, None));
        }
        let name = Reflect::get(&rec, &"name".into()).ok().and_then(|v| v.as_string()).unwrap_or_else(|| "Recovered.pcraft".into());
        let bytes_len = Reflect::get(&rec, &"bytes".into())
            .ok()
            .and_then(|v| v.dyn_into::<Blob>().ok())
            .map_or(0, |b| b.size() as usize);
        if bytes_len == 0 {
            return Ok((db, None));
        }
        Ok((db, Some(SavedSummary { name, bytes_len })))
    }

    pub(crate) async fn load_bytes(db: &IdbDatabase) -> Result<(String, Vec<u8>), String> {
        let tx = db.transaction_with_str_and_mode(STORE, IdbTransactionMode::Readonly).map_err(js_err)?;
        let store = tx.object_store(STORE).map_err(js_err)?;
        let get = store.get(&JsValue::from_str(KEY)).map_err(js_err)?;
        let rec = await_request(&get, TIMEOUT_MS).await?;
        let name = Reflect::get(&rec, &"name".into()).ok().and_then(|v| v.as_string()).unwrap_or_else(|| "Recovered.pcraft".into());
        let blob: Blob = Reflect::get(&rec, &"bytes".into()).map_err(js_err)?.dyn_into().map_err(|_| "autosave record missing Blob")?;
        let buf = JsFuture::from(blob.array_buffer()).await.map_err(js_err)?;
        Ok((name, Uint8Array::new(&buf).to_vec()))
    }

    pub(crate) async fn save_snapshot(db: &IdbDatabase, name: &str, bytes: &[u8]) -> Result<(), String> {
        if bytes.is_empty() || bytes.len() > MAX_SNAPSHOT_BYTES {
            return Err("snapshot size outside autosave bounds".into());
        }
        let parts = Array::of1(&Uint8Array::from(bytes));
        let bag = BlobPropertyBag::new();
        bag.set_type("application/octet-stream");
        let blob = Blob::new_with_u8_array_sequence_and_options(&parts, &bag).map_err(js_err)?;
        let rec = Object::new();
        let _ = Reflect::set(&rec, &"name".into(), &name.into());
        let _ = Reflect::set(&rec, &"saved_at".into(), &js_sys::Date::now().into());
        let _ = Reflect::set(&rec, &"bytes".into(), &blob.into());
        let tx = db.transaction_with_str_and_mode(STORE, IdbTransactionMode::Readwrite).map_err(js_err)?;
        let store = tx.object_store(STORE).map_err(js_err)?;
        let put = store.put_with_key(&rec, &JsValue::from_str(KEY)).map_err(js_err)?;
        let _ = await_request(&put, TIMEOUT_MS).await?;
        Ok(())
    }

    pub(crate) async fn clear_snapshot(db: &IdbDatabase) -> Result<(), String> {
        let tx = db.transaction_with_str_and_mode(STORE, IdbTransactionMode::Readwrite).map_err(js_err)?;
        let store = tx.object_store(STORE).map_err(js_err)?;
        let del = store.delete(&JsValue::from_str(KEY)).map_err(js_err)?;
        let _ = await_request(&del, TIMEOUT_MS).await?;
        Ok(())
    }
}

#[cfg(target_arch = "wasm32")]
pub(crate) use idb::{clear_snapshot, load_bytes, open_and_probe, save_snapshot};

#[cfg(test)]
mod tests {
    use super::{AutosaveSchedule, DEBOUNCE_MS, FORCE_SAVE_MS, recovery_filename};

    #[test]
    fn debounces_and_forces_autosave() {
        let mut s = AutosaveSchedule::default();
        assert!(!s.poll(Some((1, 1)), false, 100.0, false));
        assert!(!s.poll(Some((1, 1)), true, 100.0, false));
        assert!(!s.poll(Some((1, 1)), true, 100.0 + DEBOUNCE_MS - 1.0, false));
        assert!(s.poll(Some((1, 1)), true, 100.0 + DEBOUNCE_MS, false));
        s.begin((1, 1), 100.0 + DEBOUNCE_MS);
        assert!(!s.poll(Some((1, 2)), true, 100.0 + DEBOUNCE_MS + 10.0, true));
        s.finish(true);
        // Same revision already saved: no duplicate save even on force.
        assert!(!s.poll(Some((1, 1)), true, 100.0 + DEBOUNCE_MS + 500.0, true));
        // Continuous edits trigger forced save once FORCE_SAVE_MS elapses since the burst began.
        let t_dirty = 100.0 + DEBOUNCE_MS + 1_000.0;
        assert!(!s.poll(Some((1, 2)), true, t_dirty, false));
        assert!(!s.poll(Some((1, 3)), true, t_dirty + FORCE_SAVE_MS - 1.0, false));
        assert!(s.poll(Some((1, 4)), true, t_dirty + FORCE_SAVE_MS, false));
    }

    #[test]
    fn normalizes_recovery_names() {
        assert_eq!(recovery_filename("Portrait"), "Portrait.pcraft");
        assert_eq!(recovery_filename("Scene.pcraft"), "Scene.pcraft");
        assert_eq!(recovery_filename("   "), "Untitled.pcraft");
    }
}
