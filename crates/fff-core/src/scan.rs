use std::ops::ControlFlow;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::time::{Duration, SystemTime};

use rayon::prelude::*;
use tracing::{error, info};

use crate::FileSync;
use crate::error::Error;
use crate::file_picker::{FFFMode, FilePickerIgnoreOptions};
use crate::index::{build_bigram_index, sniff_binary_for_non_indexable};
use crate::parallelism::{BACKGROUND_THREAD_POOL, content_pool};
use crate::shared::{SharedFilePicker, SharedFrecency};
use crate::types::ContentCacheBudget;
use crate::watch::{BackgroundWatcher, WatcherOptions};

#[derive(Clone, Default)]
pub(crate) struct ScanSignals {
    /// Set to `true` while any scan phase is running
    pub(crate) scanning: Arc<AtomicBool>,
    /// Set to `true` once the filesystem watcher has been installed
    pub(crate) watcher_ready: Arc<AtomicBool>,
    /// Indicates that that owning picker was requested to shut down
    pub(crate) cancelled: Arc<AtomicBool>,
    /// Used to resolve conflicts if multiple rescans were triggered in a queue
    pub(crate) rescan_pending: Arc<AtomicBool>,
    /// Set by `post_scan_snapshot`, cleared by `PostScanSnapshot::drop`.
    /// DO NOT set or clear this manually — it is managed exclusively by the
    /// PostScanSnapshot lifecycle.
    pub(crate) post_scan_indexing_active: Arc<AtomicBool>,
}

/// Which optional phases a scan should run.
#[derive(Clone, Default, Debug)]
pub(crate) struct ScanConfig {
    pub(crate) warmup: bool,
    pub(crate) content_indexing: bool,
    pub(crate) watch: bool,
    pub(crate) auto_cache_budget: bool,
    pub(crate) install_watcher: bool,
    pub(crate) follow_symlinks: bool,
    pub(crate) respect_ignore_files: bool,
    pub(crate) ignore_options: FilePickerIgnoreOptions,
    pub(crate) enable_fs_root_scanning: bool,
    pub(crate) enable_home_dir_scanning: bool,
}

/// A fully-configured scan job ready to run on a background thread.
///
/// Build with [`ScanJob::from_picker`] (reads all state from the
/// current `FilePicker`) or [`ScanJob::initial`] (for the bootstrap
/// scan, before the picker is published to `SharedPicker`).
pub(crate) struct ScanJob {
    backend: crate::scm::ScmBackend,
    shared_picker: SharedFilePicker,
    shared_frecency: SharedFrecency,
    base_path: PathBuf,
    mode: FFFMode,
    signals: ScanSignals,
    config: ScanConfig,
    /// Compiled caller ignore overlay, shared with the picker and the watcher.
    /// Lives here rather than in `ScanConfig` so that stays `Copy`.
    ignore_overlay: Arc<crate::ignore::CompiledIgnoreOverlay>,
    /// Walker-maintained counter backing `get_scan_progress` on the UI
    /// side. Reset to 0 at scan start, incremented per-file by the
    /// walker. Shared `Arc` so the UI polls the same atomic.
    scanned_files_counter: Arc<AtomicUsize>,
    trace_span: tracing::Span,
}

impl ScanJob {
    pub fn new_rescan(
        shared_picker: &SharedFilePicker,
        shared_frecency: &SharedFrecency,
    ) -> Result<Option<Self>, Error> {
        let guard = shared_picker.read()?;
        let picker = guard.as_ref().ok_or(Error::FilePickerMissing)?;

        if picker.is_scan_active()
            || picker
                .signals
                .post_scan_indexing_active
                .load(Ordering::Acquire)
        {
            return Ok(None);
        }

        let backend = picker.scm_backend;
        let mode = picker.mode();
        let signals = picker.scan_signals();
        let scanned_files_counter = picker.scanned_files_counter();
        let base_path = picker.base_path().to_path_buf();
        let trace_span = picker.trace_span();
        let ignore_overlay = picker.ignore_overlay();

        let new_scan_config = ScanConfig {
            warmup: picker.has_mmap_cache(),
            content_indexing: picker.has_content_indexing(),
            watch: picker.has_watcher(),
            auto_cache_budget: !picker.has_explicit_cache_budget(),
            install_watcher: false, // the watcher is independent of rescan, it is not restarting EVER
            follow_symlinks: picker.follows_symlinks(),
            respect_ignore_files: picker.respects_ignore_files(),
            ignore_options: picker.ignore_options().clone(),
            enable_fs_root_scanning: picker.fs_root_scanning_enabled(),
            enable_home_dir_scanning: picker.home_dir_scanning_enabled(),
        };

        drop(guard); // just a sanity check

        Ok(Some(Self {
            backend,
            mode,
            signals,
            base_path,
            scanned_files_counter,
            config: new_scan_config,
            ignore_overlay,
            shared_picker: shared_picker.clone(),
            shared_frecency: shared_frecency.clone(),
            trace_span,
        }))
    }

    #[allow(clippy::too_many_arguments)]
    pub fn new_initial(
        backend: crate::scm::ScmBackend,
        shared_picker: SharedFilePicker,
        shared_frecency: SharedFrecency,
        base_path: PathBuf,
        mode: FFFMode,
        signals: ScanSignals,
        scanned_files_counter: Arc<AtomicUsize>,
        trace_span: tracing::Span,
        ignore_overlay: Arc<crate::ignore::CompiledIgnoreOverlay>,
        config: ScanConfig,
    ) -> Self {
        Self {
            backend,
            shared_picker,
            shared_frecency,
            base_path,
            mode,
            signals,
            scanned_files_counter,
            config,
            ignore_overlay,
            trace_span,
        }
    }

    /// Run the job on `BACKGROUND_THREAD_POOL`. Returns immediately.
    ///
    /// Routed through the pool — and not a fresh `std::thread::spawn` — so the
    /// orchestrator inherits rayon's QoS pin (USER_INITIATED). Without that
    /// pin, an interactive nvim's USER_INTERACTIVE main thread spawns a child
    /// at lower QoS, the walker's Zig worker pool inherits the demotion, and
    /// the kernel drifts those workers onto E-cores. On chromium that turns a
    /// ~800 ms walk into ~3 s.
    pub fn spawn(self) {
        self.signals.scanning.store(true, Ordering::Release);
        let span = self.trace_span.clone();
        BACKGROUND_THREAD_POOL.spawn(move || {
            let _g = span.enter();
            self.run();
        });
    }

    fn run(self) {
        let Self {
            backend,
            shared_picker,
            shared_frecency,
            base_path,
            mode,
            signals,
            scanned_files_counter,
            config,
            ignore_overlay,
            trace_span: _,
        } = self;

        let _scanning = ScanningGuard::new(&signals);
        scanned_files_counter.store(0, Ordering::Relaxed);

        let walk_started = SystemTime::now();

        // 1. Walk the file system and collect the list of files
        let git = FileSync::discover_scm(backend, &base_path, config.ignore_options.disable_git);
        let sync = match FileSync::walk_filesystem(
            &base_path,
            git.clone(),
            &scanned_files_counter,
            &shared_frecency,
            mode,
            config.follow_symlinks,
            config.respect_ignore_files,
            &ignore_overlay,
            &config.ignore_options,
        ) {
            Ok(sync) => sync,
            Err(e) => {
                error!(?e, "scan walk failed");
                return;
            }
        };

        // 2. Populate the file list
        let scm_status_worker;
        let previous;
        if let Ok(mut guard) = shared_picker.write()
            && let Some(picker) = guard.as_mut()
        {
            if signals.cancelled.load(Ordering::Acquire) {
                info!("scan cancelled between walk and commit, discarding");
                return;
            }

            let live_count = sync.live_count;
            previous = picker.commit_new_sync(sync);
            if config.content_indexing {
                picker.open_bigram_overlay();
            }
            scm_status_worker = Arc::clone(&picker.scm_status_worker);

            if config.auto_cache_budget && !picker.has_explicit_cache_budget() {
                picker.set_cache_budget(ContentCacheBudget::new_for_repo(live_count));
            }
        } else {
            error!("failed to install scan results into picker");
            return;
        }

        if git.is_some() && !signals.cancelled.load(Ordering::Acquire) {
            Arc::clone(&scm_status_worker)
                .on_workspace_scan(shared_picker.weaken(), shared_frecency.clone());
        }

        // BUG pinning: take the snapshot *before* the storing the scan=true, otherwise there is a tiny
        // race window when there scanned is set to true, but `post_scan_indexing_active` flag is `false`
        let snapshot = if !signals.cancelled.load(Ordering::Acquire) {
            shared_picker.read().ok().and_then(|guard| {
                guard
                    .as_ref()
                    .and_then(|picker| unsafe { picker.post_scan_snapshot() })
            })
        } else {
            None
        };

        signals.scanning.store(false, Ordering::Relaxed); // file are searchable

        // in case we do a rescan, we have to resubscribe a watcher to the new set of directories
        // all the already watched directories are not going to be resubscribed (this is internally deduped)
        if !config.install_watcher && !signals.cancelled.load(Ordering::Acquire) {
            rescubscribe_watcher_post_scan(&shared_picker);
        }

        // The post scan skips files the previous index already read as text and that did not change
        let known_text = shared_picker
            .read()
            .ok()
            .and_then(|guard| {
                guard
                    .as_ref()
                    .filter(|picker| picker.base_path() == base_path)
                    .map(|picker| picker.unchanged_text_files(&previous))
            })
            .unwrap_or_default();
        drop(previous);

        // 3. Runs post scna in parallel with git status collection. The content pool
        // keeps a long build from holding the workers that other scans need.
        if !signals.cancelled.load(Ordering::Acquire)
            && let Some(snap) = snapshot.as_ref()
        {
            content_pool().install(|| {
                Self::run_post_scan(&shared_picker, &signals, &config, snap, &known_text)
            });
        }

        drop(snapshot); // SNAPSHOT SHOULD NOT BE USED AFTER THIS POINT

        // 5. Install filesystem watcher (initial scan only).
        if config.install_watcher && config.watch && !signals.cancelled.load(Ordering::Acquire) {
            let shared_picker: &SharedFilePicker = &shared_picker;
            let shared_frecency: &SharedFrecency = &shared_frecency;
            let base_path: &std::path::Path = &base_path;

            match BackgroundWatcher::new(
                base_path.to_path_buf(),
                git,
                shared_picker.clone(),
                shared_frecency.clone(),
                WatcherOptions {
                    mode,
                    follow_symlinks: config.follow_symlinks,
                    ignore_options: config.ignore_options,
                    enable_fs_root_scanning: config.enable_fs_root_scanning,
                    enable_home_dir_scanning: config.enable_home_dir_scanning,
                },
                scm_status_worker,
                tracing::Span::current(),
            ) {
                Ok(watcher) => {
                    let mut is_installed = false;
                    if let Ok(mut guard) = shared_picker.write()
                        && let Some(picker) = guard.as_mut()
                        && picker.base_path() == base_path
                        && !signals.cancelled.load(Ordering::Acquire)
                    {
                        picker.background_watcher = Some(watcher);
                        signals.watcher_ready.store(true, Ordering::Release);
                        is_installed = true;
                    }
                    // The watcher sends no event for a change from before its start.
                    if is_installed && changed_since(shared_picker, base_path, walk_started) {
                        signals.rescan_pending.store(true, Ordering::Release);
                    }
                }
                Err(e) => error!(?e, "failed to initialize background watcher"),
            };
        }

        // 6. Drain any rescan that arrived while we were busy.
        // if user initiated a new rescan we had no way to cancel current post scan, so do it again
        if !signals.cancelled.load(Ordering::Acquire)
            && signals.rescan_pending.swap(false, Ordering::AcqRel)
        {
            match Self::new_rescan(&shared_picker, &shared_frecency) {
                Ok(Some(follow_up)) => {
                    info!("Rescheduling deferred rescan after current scan finished");
                    follow_up.spawn();
                }
                Ok(None) => {
                    // this should be practically impossible because we do not have any
                    // queue, but if somehow a new rescan was triggered JUST IN THIS MOMENT
                    // just ignore it because the ongoing one is fresh enough
                    tracing::warn!("Post scan was re-triggered, ignoring");
                }
                Err(e) => {
                    error!(?e, "Failed to reschedule deferred rescan");
                }
            }
        }
    }

    /// THIS IS VERY VERY IMPORTANT THAT ANYTHING INSIDE THIS FUNCTION TO NOT READ ANYTHING CLEARABLE OUTSIDE
    /// this is a very silly off lock implementation that actually matters, and that's why it is crafted
    /// to never read anything from the picker, it can only WRITE information using single instructions
    ///
    /// Things that are safe and immutable - file list, indexes of files, paths, and signals.
    #[tracing::instrument(skip_all, fields(warmup = ?config.warmup, indexing = ?config.content_indexing))]
    fn run_post_scan(
        shared_picker: &SharedFilePicker,
        signals: &ScanSignals,
        config: &ScanConfig,
        unsafe_snapshot: &crate::file_picker::PostScanUnsafeSnapshot,
        known_text: &[u64],
    ) {
        let Some(arena) = unsafe_snapshot
            .arena // we are never touching overlays so this arena is always correct
            .as_ref()
            .map(|s| s.as_arena_ptr())
        else {
            tracing::error!("Failed to run post scan: arena is invalid");
            return;
        };

        let files: &[crate::types::FileItem] = &unsafe_snapshot.files[..unsafe_snapshot.base_count];
        if signals.cancelled.load(Ordering::Acquire) {
            return;
        }

        if config.content_indexing {
            let indexable_count = unsafe_snapshot.indexable_count.min(files.len());
            let (indexable_files, non_indexable_files) = files.split_at(indexable_count);
            let pool = content_pool();
            let index =
                build_bigram_index(indexable_files, &unsafe_snapshot.base_path, arena, pool);

            // A root change may have replaced the picker while this index was building.
            if let Ok(mut guard) = shared_picker.write()
                && let Some(picker) = guard.as_mut()
                && !signals.cancelled.load(Ordering::Acquire)
                && picker.base_path() == unsafe_snapshot.base_path
            {
                picker.set_bigram_index(index);
            }
            crate::index::release_thread_buffers(pool);
            crate::file_picker::hint_allocator_collect(pool);

            // Bigram only sniffs files <= MAX_INDEXABLE_FILE_SIZE; large
            // unknown-extension binaries slip past it and would otherwise be
            // grep-able as text. Cheap header sniff catches those.
            if !signals.cancelled.load(Ordering::Acquire) {
                sniff_binary_for_non_indexable(
                    non_indexable_files,
                    indexable_count,
                    known_text,
                    &unsafe_snapshot.base_path,
                    arena,
                    &signals.cancelled,
                );
            }
        } else {
            // this potentially a long running as we are not parallelizing it but it's okay
            sniff_binary_for_non_indexable(
                files,
                0,
                known_text,
                &unsafe_snapshot.base_path,
                arena,
                &signals.cancelled,
            );
        }
    }
}

// Ensures early returns clear the scanning signal.
struct ScanningGuard<'a> {
    signals: &'a ScanSignals,
}

impl<'a> ScanningGuard<'a> {
    fn new(signals: &'a ScanSignals) -> Self {
        signals.scanning.store(true, Ordering::Relaxed);
        Self { signals }
    }
}

impl Drop for ScanningGuard<'_> {
    fn drop(&mut self) {
        self.signals.scanning.store(false, Ordering::Relaxed);
    }
}

/// Some file systems keep times in steps of two seconds.
const TIME_STEP: Duration = Duration::from_secs(2);
/// The files to check between two short read locks.
const CHECKED_FILES: usize = 4096;

/// Did a directory or file of the index change after `time`? A new, renamed or deleted file
/// changes its directory.
fn changed_since(shared_picker: &SharedFilePicker, base_path: &Path, time: SystemTime) -> bool {
    let time = time.checked_sub(TIME_STEP).unwrap_or(time);
    let is_changed = |path: &PathBuf| {
        std::fs::metadata(path)
            .and_then(|metadata| metadata.modified())
            .is_ok_and(|modified| modified >= time)
    };

    let mut dirs = vec![base_path.to_path_buf()];
    if let Ok(guard) = shared_picker.read()
        && let Some(picker) = guard.as_ref()
    {
        picker.for_each_dir(|dir| {
            dirs.push(dir.to_path_buf());
            ControlFlow::Continue(())
        });
    }
    if dirs.par_iter().any(is_changed) {
        return true;
    }

    let mut start = 0;
    loop {
        let files: Vec<PathBuf> = match shared_picker.read() {
            Ok(guard) => guard.as_ref().map_or_else(Vec::new, |picker| {
                let files = picker.get_files().get(start..).unwrap_or_default();
                files
                    .iter()
                    .take(CHECKED_FILES)
                    .map(|file| file.absolute_path(picker, base_path))
                    .collect()
            }),
            Err(_) => return false,
        };
        if files.is_empty() {
            return false;
        }
        if files.par_iter().any(is_changed) {
            return true;
        }
        start += files.len();
    }
}

/// If the scan encounters new directories created we have to add them to the watch list
/// this is fine because the watcher does deduplicate the entries and doesn't add a lot of
/// garbage notify watchers / fs events streams
#[tracing::instrument(skip_all)]
fn rescubscribe_watcher_post_scan(shared_picker: &SharedFilePicker) {
    let Ok(guard) = shared_picker.read() else {
        return;
    };
    let Some(picker) = guard.as_ref() else {
        return;
    };
    let Some(watcher) = picker.background_watcher.as_ref() else {
        return;
    };

    picker.for_each_dir(|dir: &std::path::Path| {
        watcher.request_watch_dir(dir.to_path_buf());
        std::ops::ControlFlow::Continue(())
    });
}

#[cfg(test)]
mod tests {
    use std::sync::mpsc;
    use std::time::{Duration, Instant};

    use super::*;
    use crate::file_picker::{FFFMode, FilePicker};
    use crate::parallelism::CONTENT_THREAD_POOL;
    use crate::{FilePickerOptions, SharedFilePicker, SharedFrecency};

    fn warmup_complete(picker: &SharedFilePicker) -> bool {
        picker
            .read()
            .ok()
            .and_then(|guard| {
                guard
                    .as_ref()
                    .map(|p| p.get_scan_progress().is_warmup_complete)
            })
            .unwrap_or(false)
    }

    // vis#438: one large content build held every background worker, so a scan of
    // a small directory in the same process stayed queued until the build ended.
    #[test]
    fn a_busy_content_pool_does_not_delay_a_path_scan() {
        let workers = CONTENT_THREAD_POOL.current_num_threads();
        let (unblock, blocked) = mpsc::channel::<()>();
        let blocked = std::sync::Arc::new(std::sync::Mutex::new(blocked));
        let (started_tx, started) = mpsc::channel::<()>();
        for _ in 0..workers {
            let blocked = std::sync::Arc::clone(&blocked);
            let started_tx = started_tx.clone();
            CONTENT_THREAD_POOL.spawn(move || {
                let _ = started_tx.send(());
                let _ = blocked
                    .lock()
                    .map(|rx| rx.recv_timeout(Duration::from_secs(10)));
            });
        }
        for _ in 0..workers {
            started
                .recv_timeout(Duration::from_secs(10))
                .expect("a content worker never started");
        }

        let tmp = tempfile::TempDir::new().unwrap();
        std::fs::write(tmp.path().join("a.txt"), "needle\n").unwrap();
        let picker = SharedFilePicker::default();
        FilePicker::new_with_shared_state(
            picker.clone(),
            SharedFrecency::default(),
            FilePickerOptions {
                base_path: tmp.path().to_string_lossy().to_string(),
                enable_content_indexing: true,
                mode: FFFMode::Ai,
                watch: false,
                ..Default::default()
            },
        )
        .expect("init");

        let scanned = picker.wait_for_scan(Duration::from_secs(5));
        std::thread::sleep(Duration::from_millis(200));
        let built_while_busy = warmup_complete(&picker);
        for _ in 0..workers {
            let _ = unblock.send(());
        }

        assert!(scanned, "the path scan waited for the busy content pool");
        assert!(
            !built_while_busy,
            "the content index was built outside the content pool"
        );
        let deadline = Instant::now() + Duration::from_secs(10);
        while !warmup_complete(&picker) && Instant::now() < deadline {
            std::thread::sleep(Duration::from_millis(20));
        }
        assert!(warmup_complete(&picker), "the content index never finished");
    }

    fn collected(root: &std::path::Path) -> FilePicker {
        let mut picker = FilePicker::new(FilePickerOptions {
            base_path: root.to_string_lossy().into_owned(),
            enable_mmap_cache: false,
            enable_content_indexing: true,
            watch: false,
            ..Default::default()
        })
        .unwrap();
        picker.collect_files().unwrap();
        picker
    }

    #[test]
    fn replaced_picker_does_not_install_its_bigram_index_into_the_successor() {
        let old_root = tempfile::tempdir().unwrap();
        // The stale index tracks the marker, but only for a file the new root does not have.
        std::fs::write(old_root.path().join("a.txt"), "unrelated words").unwrap();
        std::fs::write(old_root.path().join("b.txt"), "isolated_marker").unwrap();
        let new_root = tempfile::tempdir().unwrap();
        std::fs::write(new_root.path().join("new.txt"), "isolated_marker").unwrap();

        let shared = SharedFilePicker::default();
        let old = collected(old_root.path());
        let signals = old.scan_signals();
        *shared.write().unwrap() = Some(old);
        let snapshot = shared
            .read()
            .unwrap()
            .as_ref()
            .and_then(|picker| unsafe { picker.post_scan_snapshot() })
            .unwrap();
        // The root changes while the old post-scan is still building its index.
        let old = shared.write().unwrap().replace(collected(new_root.path()));
        let config = ScanConfig {
            warmup: false,
            content_indexing: true,
            watch: false,
            auto_cache_budget: false,
            install_watcher: false,
            follow_symlinks: false,
            respect_ignore_files: true,
            ignore_options: Default::default(),
            enable_fs_root_scanning: false,
            enable_home_dir_scanning: false,
        };
        ScanJob::run_post_scan(&shared, &signals, &config, &snapshot, &[]);
        drop(snapshot);
        drop(old);

        let guard = shared.read().unwrap();
        let picker = guard.as_ref().unwrap();
        let query = crate::grep::parse_grep_query("isolated_marker");
        let options = crate::grep::GrepSearchOptions {
            time_budget_ms: 0,
            ..Default::default()
        };
        assert_eq!(picker.grep(&query, &options).matches.len(), 1);
    }
}
