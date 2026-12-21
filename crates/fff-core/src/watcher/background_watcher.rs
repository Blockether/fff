use crate::constants::MAX_OVERFLOW_FILES;
use crate::error::Error;
use crate::file_picker::{FFFMode, FilePickerIgnoreOptions};
use crate::parallelism::indexing_pool;
use crate::rescan_stats::RescanReason;
use crate::rescan_throttle::RescanRetry;
use crate::scm::ScmStatusWorker;
use crate::scm::{ScmRepository, ScmWorkspace};
use crate::shared::{SharedFilePicker, SharedFrecency};
use crate::sort_buffer::sort_with_buffer;
use crate::watch::{RawWatchEvent, WatchEventKind};
use ignore::gitignore::{Gitignore, GitignoreBuilder};
use notify::event::{AccessKind, AccessMode, ModifyKind, RenameMode};
use notify::{Config, EventKind, EventKindMask, PathOp, RecursiveMode};
use notify_debouncer_full::{DebounceEventResult, DebouncedEvent, NoCache, new_debouncer_opt};
use parking_lot::Mutex;
use rayon::slice::ParallelSliceMut;
use std::collections::HashMap;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::sync::mpsc;
use std::time::Duration;
use tracing::{Level, debug, error, info, warn};

type Debouncer = notify_debouncer_full::Debouncer<notify::RecommendedWatcher, NoCache>;

/// Owns the file-system watcher and guarantees that all background threads
/// are fully joined before `stop()` / `Drop` returns.
pub struct BackgroundWatcher {
    debouncer: Arc<Mutex<Option<Debouncer>>>,
    watch_tx: Option<mpsc::Sender<WatchTask>>,
    owner_thread: Option<std::thread::JoinHandle<()>>,
}

#[derive(Clone, Default)]
pub(crate) struct WatcherOptions {
    pub(crate) mode: FFFMode,
    pub(crate) follow_symlinks: bool,
    pub(crate) ignore_options: FilePickerIgnoreOptions,
    pub(crate) enable_fs_root_scanning: bool,
    pub(crate) enable_home_dir_scanning: bool,
}

enum WatchTask {
    /// Only subscribe to a specific path, this is happening when we did rescun and have to update
    /// the watcher only
    Subscribe(PathBuf),
    /// This is requires a separate walk of the new directory copies or created within a scan
    /// window because it might contain subdirectories we have to walk, prune, and add to index
    IndexNewDir(PathBuf),
    Recover(RescanRetry),
}

// Sleep indefinitely when healthy. Check the deadline before taking more
// work so a stream of directory subscriptions cannot starve recovery.
fn next_task(
    rx: &mpsc::Receiver<WatchTask>,
    recovery: &mut Option<RescanRetry>,
) -> Option<WatchTask> {
    loop {
        let task = if let Some(retry) = *recovery {
            let wait = retry
                .at
                .saturating_duration_since(std::time::Instant::now());
            if wait.is_zero() {
                return recovery.take().map(WatchTask::Recover);
            }
            match rx.recv_timeout(wait) {
                Ok(task) => task,
                Err(mpsc::RecvTimeoutError::Disconnected) => return None,
                Err(mpsc::RecvTimeoutError::Timeout) => continue,
            }
        } else {
            rx.recv().ok()?
        };
        let WatchTask::Recover(retry) = task else {
            return Some(task);
        };
        if recovery.is_none_or(|current| retry.last > current.last) {
            *recovery = Some(retry);
        }
    }
}

const DEBOUNCE_TIMEOUT: Duration = Duration::from_millis(50);
/// Minimum seconds between frecency tracks of the same file in AI mode.
/// Prevents score inflation from rapid burst edits by AI agents.
const AI_MODE_COOLDOWN_SECS: u64 = 5 * 60;

impl BackgroundWatcher {
    pub(crate) fn new(
        base_path: PathBuf,
        git: Option<ScmWorkspace>,
        shared_picker: SharedFilePicker,
        shared_frecency: SharedFrecency,
        options: WatcherOptions,
        scm_status_worker: Arc<dyn ScmStatusWorker>,
        trace_span: tracing::Span,
    ) -> Result<Self, Error> {
        info!(
            "Initializing background watcher for path: {}, mode: {:?}",
            base_path.display(),
            options.mode,
        );

        // by default we do not want to allow users to search their FS root, this is very error prone
        // though some consumers would specifically allow that e.g. unikernels, windows disc
        // partition or sub file systems. By default - fail, unless user permits
        let is_fs_root = base_path.parent().is_none();
        // use rust's path api for maximum reliability of the comparison
        let is_home_dir = Some(&base_path) == std::env::home_dir().as_ref();

        if (is_fs_root && !options.enable_fs_root_scanning)
            || (is_home_dir && !options.enable_home_dir_scanning)
        {
            return Err(Error::FilesystemRoot(base_path));
        }

        // macOS: always use a single recursive FSEvent stream.
        // Per-dir NonRecursive watches create one FSEvent stream per dir.
        // The per-process FSEvent cap is lower than expected in practice
        // (4096 per process, but FFF usually is running within code editors),
        // and each failed `watch()` after the cap blocks ~40 ms on kernel retry.
        // Yes we pay for filtering events on handler phase but it is usable
        //
        // Windows doesn't seem to have a hard cap, but in practice non recursive watching
        // does a way worse job and often looses events which is not an option for us.
        //
        // Linux keeps the per-dir NonRecursive strategy: inotify has no
        // kernel-level watcher recursion, so we have to manually watch every single interested
        // directory for watch events which is in practice stable and fast if system has enough
        // spare watcher (configurable by the user, usually 100k - 1m)
        let use_recursive = cfg!(any(target_os = "macos", target_os = "windows"));

        let (watch_tx, watch_rx) = mpsc::channel::<WatchTask>();
        let watch_tx_for_debouncer = watch_tx.clone();

        let owner_weak_picker = shared_picker.weaken();
        let owner_frecency = shared_frecency.clone();
        let owner_base_path = base_path.clone();
        let owner_options = options.clone();
        let owner_git_workdir = git.clone();
        let owner_git_worker = Arc::clone(&scm_status_worker);

        let debouncer = Self::create_debouncer(
            base_path,
            git,
            shared_picker,
            shared_frecency,
            options,
            use_recursive,
            watch_tx_for_debouncer,
            scm_status_worker,
        )?;

        info!("Background file watcher initialized successfully");

        let debouncer = Arc::new(Mutex::new(Some(debouncer)));
        // Only the Linux per-dir-watch branch needs this clone; on other
        // platforms the owner thread never touches the debouncer.
        #[cfg(target_os = "linux")]
        let owner_debouncer = Arc::clone(&debouncer);

        let owner_span = trace_span.clone();
        let owner_thread = std::thread::Builder::new()
            .name("fff-watcher-own".into())
            .spawn(move || {
                let _g = owner_span.enter();
                let mut recovery = None;
                while let Some(task) = next_task(&watch_rx, &mut recovery) {
                    // if the picker is dropped we do need to exit the loop
                    let Some(strong_picker) = owner_weak_picker.upgrade() else {
                        break;
                    };

                    let (dir, is_new_dir) = match task {
                        WatchTask::Recover(retry) => {
                            if strong_picker.needs_recovery(retry) {
                                request_rescan(
                                    &strong_picker,
                                    &owner_frecency,
                                    &owner_base_path,
                                    RescanReason::KernelEventLoss,
                                );
                            }
                            continue;
                        }
                        WatchTask::Subscribe(dir) => (dir, false),
                        WatchTask::IndexNewDir(dir) => (dir, true),
                    };

                    // Register the watch BEFORE walking so files created mid-walk still handled
                    #[cfg(target_os = "linux")]
                    if !watch_dirs_nonrecursive(&owner_debouncer, std::iter::once(dir.as_path())) {
                        break;
                    }

                    if is_new_dir {
                        // need to call this on every platform to add subdirectories from the
                        // new folders to the picker, but on linux we have to handle the subdirs
                        let subdirs = index_new_directory(
                            &dir,
                            &owner_base_path,
                            &owner_options,
                            &strong_picker,
                            &owner_frecency,
                            &owner_git_workdir,
                            &owner_git_worker,
                        );

                        // on linux we manually resubscribe for new inodes
                        #[cfg(target_os = "linux")]
                        if !watch_dirs_nonrecursive(
                            &owner_debouncer,
                            subdirs.iter().map(|p| p.as_path()),
                        ) {
                            break;
                        }

                        drop(subdirs); // need it cause subdirs is unused on non-linux target'
                    }

                    drop(strong_picker);
                }

                tracing::info!("Background watcher is stopped");
            })
            .expect("failed to spawn fff-watcher-owner thread");

        Ok(Self {
            debouncer,
            watch_tx: Some(watch_tx),
            owner_thread: Some(owner_thread),
        })
    }

    #[allow(clippy::too_many_arguments)]
    fn create_debouncer(
        base_path: PathBuf,
        git: Option<ScmWorkspace>,
        shared_picker: SharedFilePicker,
        shared_frecency: SharedFrecency,
        options: WatcherOptions,
        use_recursive: bool,
        watch_tx: mpsc::Sender<WatchTask>,
        scm_status_worker: Arc<dyn ScmStatusWorker>,
    ) -> Result<Debouncer, Error> {
        let notify_config = Config::default()
            .with_follow_symlinks(false)
            // only the actual modification events, ignore the open syscals that we can generate by
            // our own grep calls and preview window rendering
            .with_event_kinds(EventKindMask::CORE);

        let git_workdir_for_handler = git.clone();
        let base_path_for_handler = base_path.clone();
        let shared_picker_for_watching = shared_picker.clone();
        let file_picker = shared_picker.weaken();
        let mut debouncer = new_debouncer_opt(
            notify_debouncer_full::Config::default()
                .with_timeout(DEBOUNCE_TIMEOUT)
                .with_tick_rate(DEBOUNCE_TIMEOUT / 2)
                .with_notify_config(notify_config),
            {
                move |result: DebounceEventResult| match result {
                    Ok(events) => {
                        let Some(file_picker) = file_picker.upgrade() else {
                            return;
                        };

                        let new_dirs = handle_debounced_events(
                            &options,
                            events,
                            &base_path_for_handler,
                            &git_workdir_for_handler,
                            &file_picker,
                            &shared_frecency,
                            &scm_status_worker,
                        );

                        // every new directory created has to be reflected in the picker state
                        for dir in new_dirs {
                            if let Err(e) = watch_tx.send(WatchTask::IndexNewDir(dir)) {
                                error!(?e, "Failed to send directory update error");
                            }
                        }
                    }
                    Err(errors) => {
                        error!("File watcher errors: {:?}", errors);
                    }
                }
            },
            // There is an issue with recommended cache implementation on macos
            // it keeps track of all the files added to the watcher which is not a problem
            // for us because any rename to the file will anyway require the removing from the
            // ordedred index and adding it back with the new name
            NoCache::new(),
        )?;

        if use_recursive {
            debouncer.watch(base_path.as_path(), RecursiveMode::Recursive)?;
            info!(
                "File watcher initialized with single recursive watch on {}",
                base_path.display(),
            );
        } else {
            debouncer.watch(base_path.as_path(), RecursiveMode::NonRecursive)?;

            const MAX_CONSECUTIVE_WATCH_FAILURES: usize = 16;

            let mut watched = 0usize;
            let mut consecutive_failures = 0usize;

            let mut directories = Vec::new();
            if let Some(guard) = shared_picker_for_watching.read().ok()
                && let Some(picker) = guard.as_ref()
            {
                picker.for_each_dir(|dir| {
                    directories.push(PathOp::watch_non_recursive(dir));
                    std::ops::ControlFlow::Continue(())
                });
            }
            // The debouncer keeps sorted roots; append in order and register off-lock.
            indexing_pool().install(|| {
                directories.par_sort_unstable_by(|left, right| left.as_path().cmp(right.as_path()));
            });
            let mut directories = directories.into_iter();
            'register: loop {
                let mut batch = directories.by_ref().take(1024).collect::<Vec<_>>();
                if batch.is_empty() {
                    break;
                }
                loop {
                    let batch_len = batch.len();
                    match debouncer.update_paths(batch) {
                        Ok(()) => {
                            watched += batch_len;
                            consecutive_failures = 0;
                            break;
                        }
                        Err(error) => {
                            let applied = batch_len.saturating_sub(
                                error.remaining.len() + usize::from(error.origin.is_some()),
                            );
                            watched += applied;
                            if applied > 0 {
                                consecutive_failures = 0;
                            }
                            consecutive_failures += 1;
                            if consecutive_failures <= 4 {
                                warn!(
                                    error = %error.source,
                                    path = ?error.origin.as_ref().map(PathOp::as_path),
                                    watched,
                                    "Failed to register directory watch"
                                );
                            }
                            if consecutive_failures >= MAX_CONSECUTIVE_WATCH_FAILURES {
                                warn!(
                                    consecutive_failures,
                                    watched,
                                    "Giving up setting file watcher for all the directories. Check if your system has enough fs watchers limit."
                                );
                                break 'register;
                            }
                            batch = error.remaining;
                            if batch.is_empty() {
                                break;
                            }
                        }
                    }
                }
            }

            tracing::info!(
                ?watched,
                path = ?base_path.display(),
                "File watcher initialized"
            );
        }

        // The .git directory is excluded from the file list but we still need
        // to observe changes that affect git status (staging, unstaging,
        // committing, branch switches, merges, etc)
        if let Some(git) = git {
            for dir in git.backend.watch_dirs(&git.metadata) {
                if dir.is_dir()
                    && let Err(error) = debouncer.watch(&dir, RecursiveMode::NonRecursive)
                {
                    warn!(?dir, %error, "Failed to watch SCM metadata");
                }
            }
        }

        Ok(debouncer)
    }

    /// Signal the watcher to shut down without blocking on its worker
    /// threads. Safe to call from any context, including while holding
    /// the [`SharedFilePicker`] write lock.
    pub fn stop(&mut self) {
        self.watch_tx.take();
        if let Some(debouncer) = self.debouncer.lock().take() {
            debouncer.stop_nonblocking();
        }

        self.owner_thread.take();

        info!("Background file watcher stop signaled");
    }

    pub(crate) fn request_recovery(&self, retry: RescanRetry) {
        if let Some(tx) = &self.watch_tx {
            let _ = tx.send(WatchTask::Recover(retry));
        }
    }

    pub(crate) fn request_watch_dir(&self, dir: PathBuf) -> bool {
        match self.watch_tx.as_ref() {
            Some(tx) => tx.send(WatchTask::Subscribe(dir)).is_ok(),
            None => false,
        }
    }
}

impl Drop for BackgroundWatcher {
    fn drop(&mut self) {
        self.stop();
    }
}

fn request_rescan(
    shared_picker: &SharedFilePicker,
    shared_frecency: &SharedFrecency,
    base_path: &Path,
    reason: RescanReason,
) -> bool {
    match shared_picker.trigger_full_rescan_with_reason(shared_frecency, reason) {
        Ok(true) => {
            warn!(%reason, "Triggering full rescan");
            shared_picker.watch_registry().dispatch_rescan(base_path);
            true
        }
        Ok(false) => false,
        Err(e) => {
            error!(%reason, "Failed to trigger full rescan: {:?}", e);
            false
        }
    }
}

#[tracing::instrument(name = "fs_events", skip(options, events, shared_picker, shared_frecency, scm_status_worker), fields(mode = ?options.mode), level = Level::DEBUG)]
pub(crate) fn handle_debounced_events(
    options: &WatcherOptions,
    events: Vec<DebouncedEvent>,
    base_path: &Path,
    git_workdir: &Option<ScmWorkspace>,
    shared_picker: &SharedFilePicker,
    shared_frecency: &SharedFrecency,
    scm_status_worker: &Arc<dyn ScmStatusWorker>,
) -> Vec<PathBuf> {
    let repo = git_workdir.as_ref().and_then(|p| p.open().ok());
    let ignore_options = &options.ignore_options;
    // Clone the latest walker's rules once per batch to release the lock before filtering.
    let (walker_rules, respect_ignore_files, overlay) = shared_picker
        .read()
        .ok()
        .and_then(|g| {
            g.as_ref().map(|p| {
                (
                    p.ignore_rules(),
                    p.respects_ignore_files(),
                    p.ignore_overlay(),
                )
            })
        })
        .unwrap_or_else(|| (None, true, Arc::new(Default::default())));
    let mut filter = IgnoreFilter::new(
        base_path,
        walker_rules,
        repo.as_ref().zip(git_workdir.as_ref()),
        respect_ignore_files,
        overlay,
        ignore_options.disable_git,
    );
    let mut need_full_git_rescan = false;
    let mut batch_overflow_attempted = false;
    let mut paths_to_remove = Vec::new();
    let mut dirs_to_remove: Vec<PathBuf> = Vec::new();
    let mut paths_to_add_or_modify = Vec::new();
    let mut new_dirs_to_watch = Vec::new();
    let mut affected_paths_count = 0usize;
    let mut explicit_renames: Vec<(PathBuf, PathBuf)> = Vec::new();

    let watch_registry = shared_picker.watch_registry();
    let need_events_propagation = watch_registry.is_active();

    let try_trigger_full_rescan =
        |reason| request_rescan(shared_picker, shared_frecency, base_path, reason);

    for debounced_event in &events {
        // It is very important to not react to the access errors because we inevitably
        // gonna trigger the sync by our own preview or other unnecessary noise
        if matches!(
            debounced_event.event.kind,
            EventKind::Access(
                AccessKind::Read
                    | AccessKind::Open(_)
                    | AccessKind::Close(AccessMode::Read | AccessMode::Execute)
            )
        ) {
            continue;
        }

        // When macOS FSEvents (or other backends) overflow their event buffer, the kernel
        // drops individual events and emits a rescan flag telling us to re-scan the subtree
        if debounced_event.event.need_rescan() {
            // An inotify queue overflow has no paths at all.
            let small_and_known = !debounced_event.event.paths.is_empty()
                && debounced_event.event.paths.len() < 16
                && debounced_event
                    .paths
                    .iter()
                    // but we are smart enough and not falling into the paths
                    .all(|p| !p.is_dir() && !filter.is_ignored(p, false));

            if !small_and_known && try_trigger_full_rescan(RescanReason::KernelEventLoss) {
                return Vec::new();
            }

            // Small batches and throttled rescans fall through: the listed
            // paths are still applied incrementally below.
        }

        tracing::debug!(event = ?debounced_event.event, "Processing FS event");

        // Backends that pair the halves for us hand over [from, to] directly.
        // The per-path pass below still classifies both, we only note the link.
        if let EventKind::Modify(ModifyKind::Name(RenameMode::Both)) = debounced_event.event.kind
            && let [from, to] = debounced_event.event.paths.as_slice()
        {
            explicit_renames.push((from.clone(), to.clone()));
        }

        for path in &debounced_event.event.paths {
            let ignore_file_changed = match path.file_name().and_then(|f| f.to_str()) {
                Some(".ignore") => !ignore_options.disable_ignore_files,
                Some(".gitignore") => !ignore_options.disable_git,
                _ => false,
            };
            if ignore_file_changed {
                if path
                    .parent()
                    .is_some_and(|parent| filter.is_ignored(parent, true))
                {
                    continue;
                }

                info!(
                    "Detected change in ignore definition file: {}",
                    path.display()
                );

                if try_trigger_full_rescan(RescanReason::IgnoreFileChanged) {
                    return Vec::new();
                }

                // Throttled: fall through so the ignore file itself stays
                // indexed; the stale rules heal on the next admitted rescan.
            }

            if is_dotgit_change_affecting_status(path, git_workdir) {
                need_full_git_rescan = true;
            }

            // bare repos keep worktree git dirs outside of any `.git` component
            if crate::scm::is_metadata_path(
                path,
                git_workdir.as_ref().map(|workspace| workspace.backend),
            ) || git_workdir
                .as_ref()
                .is_some_and(|workspace| workspace.git_path(path).starts_with(&workspace.metadata))
            {
                continue;
            }

            // Use a combination of event kind and filesystem state to decide
            // whether a path is an addition/modification or a removal.
            //
            // We cannot rely on `path.exists()` alone because:
            //   - A freshly created file might not be visible yet (race).
            //   - macOS FSEvents uses Modify(Name(Any)) for both rename-in
            //     and rename-out, so we must stat the path to disambiguate.
            //
            // We cannot rely on event kind alone because:
            //   - Remove events are not always emitted (macOS often sends
            //     Modify(Name(Any)) instead of Remove).
            let is_removal = matches!(debounced_event.event.kind, EventKind::Remove(_));

            // Directory-level remove: both fsevents and inotify delivers a single
            // `Remove(Folder)` event for a whole directory tree (e.g.
            // after `git reset --hard` wipes a dir full of staged-but-
            // uncommitted files).
            let is_folder_removal = matches!(
                debounced_event.event.kind,
                EventKind::Remove(notify::event::RemoveKind::Folder)
            );

            let is_removed = is_folder_removal || is_removal || !path.exists();

            let (is_dir, is_ignored) = if is_removed {
                (false, true)
            } else {
                let is_dir = path.is_dir();
                (is_dir, filter.is_ignored(path, is_dir))
            };

            if is_folder_removal {
                dirs_to_remove.push(path.to_path_buf());
            } else if is_removed {
                // best effort but doesn't require a stat and generally correct
                let maybe_directory = !matches!(
                    debounced_event.event.kind,
                    EventKind::Remove(notify::event::RemoveKind::File)
                );

                paths_to_remove.push((path.as_path(), maybe_directory));
            } else if is_dir {
                // A throttled rescan marker names a subtree to rescan, not a new directory:
                // walking it would bypass the throttle. The next admitted rescan catches up.
                if !is_ignored && !debounced_event.event.need_rescan() {
                    new_dirs_to_watch.push(path.to_path_buf());
                }
            } else if !is_ignored {
                // For additions/modifications, still filter gitignored files.
                paths_to_add_or_modify.push(path.as_path());
            }
        }

        affected_paths_count += debounced_event.event.paths.len();
        if !batch_overflow_attempted && affected_paths_count > MAX_OVERFLOW_FILES * 4 {
            batch_overflow_attempted = true;
            warn!(
                ?affected_paths_count,
                max = MAX_OVERFLOW_FILES * 4,
                "Too many affected paths in a single batch, triggering full rescan",
            );

            if try_trigger_full_rescan(RescanReason::EventBatchOverflow) {
                return Vec::new();
            }
        }
    }

    // It's important to get the allocated sort
    sort_with_buffer(paths_to_add_or_modify.as_mut_slice(), |a, b| {
        a.as_os_str().cmp(b.as_os_str())
    });
    paths_to_add_or_modify.dedup_by(|a, b| a.as_os_str().eq(b.as_os_str()));

    info!(
        "Event processing summary: {} to remove, {} dirs to remove, {} to add/modify, {} new dirs",
        paths_to_remove.len(),
        dirs_to_remove.len(),
        paths_to_add_or_modify.len(),
        new_dirs_to_watch.len()
    );

    if paths_to_remove.is_empty()
        && dirs_to_remove.is_empty()
        && paths_to_add_or_modify.is_empty()
        && !need_full_git_rescan
    {
        debug!("No file index changes to apply");
        return new_dirs_to_watch;
    }

    let mut files_to_update_git_status = Vec::new();
    let mut index_update_rejected = false;
    let mut overflow_count = 0;
    let mut removed_from_dirs = Vec::new();
    // Destination path -> (kind, rename source). One entry per path, so a
    // remove+add pair recognised as a rename collapses into a single event.
    let mut watch_events: ahash::AHashMap<PathBuf, (WatchEventKind, Option<PathBuf>)> =
        ahash::AHashMap::new();
    // Destination -> source for every rename recognised in this batch.
    let mut renames: ahash::AHashMap<PathBuf, PathBuf> = ahash::AHashMap::new();

    if !paths_to_remove.is_empty()
        || !dirs_to_remove.is_empty()
        || !paths_to_add_or_modify.is_empty()
    {
        debug!(
            "Applying file index changes: {} to remove, {} dirs to remove, {} to add/modify",
            paths_to_remove.len(),
            dirs_to_remove.len(),
            paths_to_add_or_modify.len(),
        );

        let Ok(mut guard) = shared_picker.write() else {
            error!("Failed to acquire file picker write lock");
            return new_dirs_to_watch;
        };
        let Some(ref mut picker) = *guard else {
            error!("File picker not initialized");
            return new_dirs_to_watch;
        };

        // Must run before the removals below, while the vanished files still
        // carry their indexed size/mtime.
        renames.extend(detect_renames(
            picker,
            base_path,
            &paths_to_remove,
            &paths_to_add_or_modify,
            &explicit_renames,
        ));

        for (path, may_be_dir) in &paths_to_remove {
            let removed = picker.remove_file_by_path(path);

            if removed {
                if need_events_propagation {
                    watch_events.insert(path.to_path_buf(), (WatchEventKind::Removed, None));
                }
            } else if *may_be_dir {
                // Not an indexed file: likely a dir renamed out of the tree
                // (no Remove(Folder) is emitted), expand it per indexed file.
                dirs_to_remove.push(path.to_path_buf());
            }
        }

        // Single index scan for all dirs; misses (never-indexed paths) are free.
        dirs_to_remove.sort_unstable();
        dirs_to_remove.dedup();
        if !dirs_to_remove.is_empty() {
            let dirs = dirs_to_remove.iter().map(PathBuf::as_path);
            if need_events_propagation {
                picker.remove_all_files_in_dirs_with_callback(dirs, |path| {
                    removed_from_dirs.push(path.to_path_buf());
                })
            } else {
                picker.remove_all_files_in_dirs(dirs)
            };
        }

        if need_events_propagation {
            for path in removed_from_dirs.drain(..) {
                watch_events.insert(path, (WatchEventKind::Removed, None));
            }
        }

        files_to_update_git_status.reserve(paths_to_add_or_modify.len());
        let mut landed_renames = ahash::AHashSet::with_capacity(renames.len());
        for path in &paths_to_add_or_modify {
            if picker.get_overflow_files().len() >= MAX_OVERFLOW_FILES
                && picker.get_file_by_path(path).is_none()
            {
                index_update_rejected = true;
                break;
            }

            let existed = need_events_propagation && picker.get_file_by_path(path).is_some();

            if picker.handle_create_or_modify(path).is_some() {
                files_to_update_git_status.push(path.to_path_buf());
                if renames.contains_key(*path) {
                    landed_renames.insert(path.to_path_buf());
                }
                if need_events_propagation {
                    let event = match renames.get(*path) {
                        Some(from) => (WatchEventKind::Renamed, Some(from.clone())),
                        None if existed => (WatchEventKind::Modified, None),
                        None => (WatchEventKind::Created, None),
                    };

                    watch_events.insert(path.to_path_buf(), event);
                }
            } else {
                index_update_rejected = true;
            }
        }

        // A destination the picker rejected is not a rename: its source stays
        // Removed and no history is carried. For the rest, the move is one event.
        renames.retain(|to, _| landed_renames.contains(to));
        if need_events_propagation {
            for from in renames.values() {
                watch_events.remove(from);
            }
        }

        overflow_count = picker.get_overflow_files().len();
    }

    info!(
        files_updated = files_to_update_git_status.len(),
        overflow_count, "File index changes applied",
    );

    let rescan_started = if index_update_rejected || overflow_count > MAX_OVERFLOW_FILES {
        let reason = if index_update_rejected {
            RescanReason::IndexUpdateRejected
        } else {
            RescanReason::OverflowCapacity
        };

        info!(%reason, "Watcher faced limit of index overflow. Triggering rescan");
        try_trigger_full_rescan(reason)
    } else {
        false
    };

    // When the rescan is throttled the incrementally applied changes are
    // still the freshest state we have — propagate them to subscribers.
    if !rescan_started && need_events_propagation {
        watch_registry.dispatch(
            base_path,
            watch_events
                .into_iter()
                .map(|(path, (kind, from))| RawWatchEvent {
                    path,
                    kind,
                    is_ignored: false,
                    from,
                })
                .collect(),
        );
    }

    // Carry the access history onto the new path. Copied, not moved: checking
    // out a revision where the old path exists again must still rank it.
    if !renames.is_empty() {
        let mut carried = Vec::new();
        if let Ok(frecency_guard) = shared_frecency.read()
            && let Some(ref frecency) = *frecency_guard
        {
            for (to, from) in &renames {
                match frecency.copy_history(from, to) {
                    Ok(true) => carried.push(to.clone()),
                    Ok(false) => {}
                    Err(e) => error!(
                        ?from,
                        ?to,
                        "Failed to carry frecency over a rename: {:?}",
                        e
                    ),
                }
            }
        }

        if !carried.is_empty() {
            info!(count = carried.len(), "Carried frecency across renames");
            if let Ok(mut picker_guard) = shared_picker.write()
                && let Some(ref mut picker) = *picker_guard
                && let Ok(frecency_guard) = shared_frecency.read()
                && let Some(ref frecency) = *frecency_guard
            {
                for path in &carried {
                    let _ = picker.update_single_file_frecency(path, frecency);
                }
            }
        }
    }

    // AI mode: auto-track frecency for all modified/created files.
    // Uses a 5-minute cooldown per file to prevent score inflation from rapid
    // burst edits (AI agents often edit the same file many times in minutes).
    // This runs after apply_changes so the picker write lock is released.
    if options.mode.is_ai() && !paths_to_add_or_modify.is_empty() {
        let mut tracked_count = 0usize;
        let shared_base = shared_picker.read().ok().and_then(|guard| {
            guard
                .as_ref()?
                .worktree_shared_base()
                .map(Path::to_path_buf)
        });
        if let Ok(frecency_guard) = shared_frecency.read()
            && let Some(ref frecency) = *frecency_guard
        {
            for path in &paths_to_add_or_modify {
                // Skip if this file was tracked less than 5 minutes ago
                let should_track = match frecency.seconds_since_last_access(path) {
                    Ok(Some(secs)) => secs >= AI_MODE_COOLDOWN_SECS,
                    Ok(None) => true, // Never tracked before
                    Err(_) => true,   // DB error, track anyway
                };
                if !should_track {
                    continue;
                }

                let shared = shared_base
                    .as_deref()
                    .and_then(|shared_base| crate::scm::shared_twin(path, base_path, shared_base));
                if let Err(e) = frecency.track_access_shared(path, shared.as_deref()) {
                    error!("Failed to track frecency for {:?}: {:?}", path, e);
                } else {
                    tracked_count += 1;
                }
            }
            if tracked_count > 0 {
                info!("AI mode: tracked frecency for {} files", tracked_count);
            }
        }

        // Update in-memory frecency scores for tracked files
        if tracked_count > 0
            && let Ok(mut picker_guard) = shared_picker.write()
            && let Some(ref mut picker) = *picker_guard
            && let Ok(frecency_guard) = shared_frecency.read()
            && let Some(ref frecency) = *frecency_guard
        {
            for path in &paths_to_add_or_modify {
                let _ = picker.update_single_file_frecency(path, frecency);
            }
        }
    }

    // do not try to update the paths if we anyway going to rescan everything from scratch
    // no repo => no consumer thread, so don't accumulate paths nobody will drain
    if !index_update_rejected && repo.is_some() {
        if need_full_git_rescan {
            // A full git rescan re-reads every tracked path (including ones that just
            // went clean after a commit), so it already subsumes the per-path update.
            scm_status_worker.request_full_rescan();
        } else if !files_to_update_git_status.is_empty() {
            scm_status_worker.enqueue_paths(files_to_update_git_status);
        }
    }

    new_dirs_to_watch
}

pub(crate) fn index_new_directory(
    dir: &Path,
    base_path: &Path,
    options: &WatcherOptions,
    shared_picker: &SharedFilePicker,
    shared_frecency: &SharedFrecency,
    git_workdir: &Option<ScmWorkspace>,
    scm_status_worker: &Arc<dyn ScmStatusWorker>,
) -> Vec<PathBuf> {
    let repo = git_workdir.as_ref().and_then(|p| p.open().ok());
    let Some((walker_rules, respect_ignore_files, overlay)) =
        shared_picker.read().ok().and_then(|g| {
            g.as_ref().map(|p| {
                (
                    p.ignore_rules(),
                    p.respects_ignore_files(),
                    p.ignore_overlay(),
                )
            })
        })
    else {
        return Vec::new();
    };
    let ignore_options = &options.ignore_options;

    // Walk from the original root when caller patterns depend on that root.
    let (walk_base, scope) = if ignore_options.extra_ignore.is_empty() {
        (dir, None)
    } else {
        (base_path, Some(dir))
    };

    let walk = match crate::walk::walk_collect_files(
        walk_base,
        git_workdir.as_ref().map(|workspace| workspace.backend),
        options.follow_symlinks,
        respect_ignore_files,
        &overlay,
        1,
        &Arc::new(std::sync::atomic::AtomicUsize::new(0)),
        ignore_options,
        scope,
    ) {
        Ok(walk) => walk,
        Err(e) => {
            warn!(?e, dir = %dir.display(), "Failed to walk new directory");
            return Vec::new();
        }
    };

    // Subtree-rooted walks still need to check the original root's ignore rules.
    let mut filter = IgnoreFilter::new(
        base_path,
        walker_rules,
        repo.as_ref().zip(git_workdir.as_ref()),
        respect_ignore_files,
        overlay,
        ignore_options.disable_git,
    );
    let mut join_unless_ignored = |relative_path: &str, is_dir: bool| -> Option<PathBuf> {
        let path = walk_base.join(relative_path);
        (scope.is_some() || !filter.is_ignored(&path, is_dir)).then_some(path)
    };

    let files_to_add: Vec<PathBuf> = walk
        .pairs
        .iter()
        .filter_map(|(_, path)| join_unless_ignored(path, false))
        .collect();

    let subdirs: Vec<PathBuf> = walk
        .dirs
        .iter()
        .filter_map(|path| join_unless_ignored(path.trim_end_matches('/'), true))
        .collect();

    if files_to_add.is_empty() {
        return subdirs;
    }

    let mut indexed_files = Vec::with_capacity(files_to_add.len().min(MAX_OVERFLOW_FILES));
    let mut index_update_rejected = false;
    {
        let Ok(mut guard) = shared_picker.write() else {
            return subdirs;
        };

        let Some(ref mut picker) = *guard else {
            return subdirs;
        };

        picker.handle_directory_create(dir);
        for subdir in &subdirs {
            picker.handle_directory_create(subdir);
        }
        for path in files_to_add {
            if picker.handle_create_or_modify(&path).is_some() {
                indexed_files.push(path);
            } else {
                index_update_rejected = true;
                break;
            }
        }
    }

    if indexed_files.is_empty() {
        return subdirs;
    }
    let added = indexed_files.len();

    let watch_registry = shared_picker.watch_registry();
    // Capacity rejection cannot fall back to incremental processing if a rescan is throttled.
    let rescan_started = if index_update_rejected {
        match shared_picker.trigger_full_rescan_async(shared_frecency) {
            Ok(()) => {
                watch_registry.dispatch_rescan(base_path);
                true
            }
            Err(e) => {
                error!(?e, dir = %dir.display(), "Failed to rescan after new-directory overflow");
                false
            }
        }
    } else {
        false
    };

    if !rescan_started && watch_registry.is_active() {
        let events = indexed_files
            .iter()
            .map(|path| RawWatchEvent {
                path: path.clone(),
                kind: WatchEventKind::Created,
                is_ignored: false,
                from: None,
            })
            .collect();

        watch_registry.dispatch(base_path, events);
    }

    if !rescan_started && repo.is_some() {
        scm_status_worker.enqueue_paths(indexed_files);
    }

    debug!(
        "Indexed new {} files from new directory {}",
        added,
        dir.display(),
    );

    subdirs
}

#[cfg(target_os = "linux")]
fn watch_dirs_nonrecursive<'a>(
    debouncer: &Mutex<Option<Debouncer>>,
    dirs: impl Iterator<Item = &'a Path>,
) -> bool {
    let mut guard = debouncer.lock();
    let Some(debouncer) = guard.as_mut() else {
        return false;
    };

    for dir in dirs {
        if let Err(e) = debouncer.watch(dir, RecursiveMode::NonRecursive) {
            warn!(
                ?e,
                dir = %dir.display(),
                "Failed to init watcher for new directory"
            );
        }
    }

    true
}

struct IgnoreFilter<'a> {
    base_path: &'a Path,
    // Ignore rules from the last walk.
    rules: Option<Arc<crate::walk::WalkIgnoreRules>>,
    // Consult the active repository when the walker has no cached rules.
    repo: Option<(&'a ScmRepository, &'a ScmWorkspace)>,
    /// Mirrors the picker's scan policy: when false nothing is ever ignored,
    /// so watcher updates cannot re-drop files the walk deliberately kept.
    respect_ignore_files: bool,
    /// The SAME caller overlay the walk used: without it the watcher would
    /// re-admit `exclude_globs` files and re-drop `unignore_globs` ones.
    overlay: Arc<crate::ignore::CompiledIgnoreOverlay>,
    /// Set only when libgit2 answers and an ancestor of the base is ignored.
    ignored_ancestor_base: Option<IgnoredAncestorBase>,
    disable_git: bool,
}

impl<'a> IgnoreFilter<'a> {
    fn new(
        base_path: &'a Path,
        rules: Option<Arc<crate::walk::WalkIgnoreRules>>,
        repo: Option<(&'a ScmRepository, &'a ScmWorkspace)>,
        respect_ignore_files: bool,
        overlay: Arc<crate::ignore::CompiledIgnoreOverlay>,
        disable_git: bool,
    ) -> Self {
        let ignored_ancestor_base = match (rules.is_none() && respect_ignore_files, repo) {
            (true, Some((repo, workspace))) => {
                IgnoredAncestorBase::detect(base_path, repo, workspace, &overlay)
            }
            _ => None,
        };
        Self {
            base_path,
            rules,
            repo,
            respect_ignore_files,
            overlay,
            ignored_ancestor_base,
            disable_git,
        }
    }

    /// Whether `path` (absolute) is ignored.
    fn is_ignored(&mut self, path: &Path, is_dir: bool) -> bool {
        // Cache trees are pruned by the walk under BOTH ignore policies; the
        // watcher must agree or it re-adds what the walk deliberately dropped.
        // Only inspect the base-relative path: a project may itself live below
        // an ancestor named `.cache` or another cache-directory name.
        let rel = path.strip_prefix(self.base_path).ok();
        if rel.is_some_and(crate::ignore::has_cache_dir_component) {
            return true;
        }
        // The caller overlay outranks the ignore files in BOTH directions.
        if let Some(rel) = rel {
            if self.overlay.is_excluded(rel, false) {
                return true;
            }
            if self.overlay.is_unignored(rel, false) {
                return false;
            }
        }
        if !self.respect_ignore_files {
            return false;
        }
        if let Some(rules) = self.rules.as_mut() {
            let Ok(relative) = path.strip_prefix(self.base_path) else {
                return false;
            };
            // Ripgrep caches directory rules. Start each batch with the unloaded matcher.
            #[cfg(not(feature = "zlob"))]
            let rules = Arc::make_mut(rules);
            return rules.is_ignored(relative, is_dir);
        }
        match self.repo {
            Some((repo, workspace)) => {
                repo.is_ignored(&workspace.git_path(path))
                    && self.ignored_ancestor_base.as_ref().is_none_or(|base| {
                        base.is_ignored(
                            &workspace.git_path(self.base_path),
                            &workspace.git_path(path),
                        )
                    })
            }
            None if self.disable_git => false,
            // No repo and no rules: the non-code-dir heuristic, applied to the
            // base-relative path so ancestors of the base (e.g. a temp dir
            // under AppData/Local on Windows) never match.
            None => crate::ignore::is_non_code_directory(
                path.strip_prefix(self.base_path).unwrap_or(path),
            ),
        }
    }
}

/// Ignore files of one directory, in the walk's precedence order: custom
/// names, `.ignore`, then `.gitignore`.
type DirIgnoreFiles = [Option<Gitignore>; 3];

/// The walk starts at the base and never tests the directories above it, but
/// libgit2 tests every ancestor. When an ancestor of the base is ignored,
/// libgit2 calls every event path ignored; this repeats the walk's own
/// decision for the components below the base.
struct IgnoredAncestorBase {
    workdir: PathBuf,
    custom_names: Vec<String>,
    /// `info/exclude`, then the global excludes: below every ignore file.
    excludes: [Gitignore; 2],
    dirs: Mutex<HashMap<PathBuf, Arc<DirIgnoreFiles>>>,
}

impl IgnoredAncestorBase {
    fn detect(
        base_path: &Path,
        repo: &ScmRepository,
        workspace: &ScmWorkspace,
        overlay: &crate::ignore::CompiledIgnoreOverlay,
    ) -> Option<Self> {
        let workdir = workspace.workdir.clone();
        let physical = workspace.git_path(base_path);
        if physical == workdir || !physical.starts_with(&workdir) {
            return None;
        }
        // The trailing separator makes libgit2 match `dir/` rules on the base too.
        let mut base_dir = physical.as_os_str().to_owned();
        base_dir.push(std::path::MAIN_SEPARATOR_STR);
        if !repo.is_ignored(Path::new(&base_dir)) {
            return None;
        }
        let mut exclude = GitignoreBuilder::new(&workdir);
        exclude.add(workspace.metadata.join("info/exclude"));
        Some(Self {
            excludes: [
                exclude.build().unwrap_or_else(|_| Gitignore::empty()),
                Gitignore::global().0,
            ],
            workdir,
            custom_names: overlay.source().custom_ignore_filenames.clone(),
            dirs: Mutex::new(HashMap::new()),
        })
    }

    fn is_ignored(&self, base_path: &Path, path: &Path) -> bool {
        let Ok(relative) = path.strip_prefix(base_path) else {
            return false;
        };
        let mut chain: Vec<_> = base_path
            .ancestors()
            .take_while(|dir| dir.starts_with(&self.workdir))
            .map(|dir| self.dir_files(dir))
            .collect();
        chain.reverse();

        let mut current = base_path.to_path_buf();
        let mut components = relative.components().peekable();
        while let Some(component) = components.next() {
            current.push(component);
            let is_last = components.peek().is_none();
            if Self::matches(
                &chain,
                &self.excludes,
                &current,
                !is_last || current.is_dir(),
            ) {
                return true;
            }
            if !is_last {
                chain.push(self.dir_files(&current));
            }
        }
        false
    }

    fn matches(
        chain: &[Arc<DirIgnoreFiles>],
        excludes: &[Gitignore],
        path: &Path,
        is_dir: bool,
    ) -> bool {
        let layered = (0..3).flat_map(|kind| {
            chain
                .iter()
                .rev()
                .filter_map(move |files| files[kind].as_ref())
        });
        layered
            .chain(excludes)
            .map(|rules| rules.matched(path, is_dir))
            .find(|found| !found.is_none())
            .is_some_and(|found| found.is_ignore())
    }

    fn dir_files(&self, dir: &Path) -> Arc<DirIgnoreFiles> {
        if let Some(files) = self.dirs.lock().get(dir) {
            return Arc::clone(files);
        }
        let custom: Vec<&str> = self.custom_names.iter().map(String::as_str).collect();
        let files = Arc::new([
            load_ignore_files(dir, &custom),
            load_ignore_files(dir, &[".ignore"]),
            load_ignore_files(dir, &[".gitignore"]),
        ]);
        self.dirs
            .lock()
            .insert(dir.to_path_buf(), Arc::clone(&files));
        files
    }
}

fn load_ignore_files(dir: &Path, names: &[&str]) -> Option<Gitignore> {
    let mut builder = GitignoreBuilder::new(dir);
    let mut found = false;
    for name in names {
        let file = dir.join(name);
        if file.is_file() {
            found = true;
            builder.add(file);
        }
    }
    found.then(|| builder.build().ok()).flatten()
}

fn is_dotgit_change_affecting_status(changed: &Path, workspace: &Option<ScmWorkspace>) -> bool {
    workspace.as_ref().is_some_and(|workspace| {
        workspace
            .git_path(changed)
            .strip_prefix(&workspace.metadata)
            .is_ok_and(|relative| workspace.backend.status_metadata_changed(relative))
    })
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
struct FileIdentity {
    size: u64,
    mtime: u64,
}

// Returns destination -> source. Explicit pairs from the OS win outright; the
// rest is inferred from files that kept their exact size and mtime. Call while
// the removed paths are still indexed — that is the only source of their
// metadata once they are gone from disk.
fn detect_renames(
    picker: &crate::file_picker::FilePicker,
    base_path: &Path,
    paths_to_remove: &[(&Path, bool)],
    paths_to_add_or_modify: &[&Path],
    explicit: &[(PathBuf, PathBuf)],
) -> ahash::AHashMap<PathBuf, PathBuf> {
    // Subscribers only ever see paths relative to the base, so a move that
    // crosses the boundary stays a plain removal or creation.
    let mut renames: ahash::AHashMap<PathBuf, PathBuf> = explicit
        .iter()
        .filter(|(from, to)| from != to && from.starts_with(base_path) && to.starts_with(base_path))
        .map(|(from, to)| (to.clone(), from.clone()))
        .collect();

    if paths_to_remove.is_empty() || paths_to_add_or_modify.is_empty() {
        return renames;
    }

    let explicit_sources: ahash::AHashSet<&Path> = renames.values().map(PathBuf::as_path).collect();
    let removed: Vec<(PathBuf, FileIdentity)> = paths_to_remove
        .iter()
        .filter(|(path, _)| !explicit_sources.contains(path))
        .filter_map(|(path, _)| {
            let file = picker.get_file_by_path(path)?;
            Some((
                path.to_path_buf(),
                FileIdentity {
                    size: file.size,
                    mtime: file.modified,
                },
            ))
        })
        .collect();

    let added: Vec<(PathBuf, FileIdentity)> = paths_to_add_or_modify
        .iter()
        .filter(|path| !renames.contains_key(**path))
        // A path already live in the index was edited, not moved into place.
        .filter(|path| {
            picker
                .get_file_by_path(path)
                .is_none_or(|file| file.is_deleted())
        })
        .filter_map(|path| {
            let meta = std::fs::metadata(path).ok()?;
            let mtime = meta
                .modified()
                .ok()?
                .duration_since(std::time::UNIX_EPOCH)
                .ok()?
                .as_secs();
            Some((
                path.to_path_buf(),
                FileIdentity {
                    size: meta.len(),
                    mtime,
                },
            ))
        })
        .collect();

    for (from, to) in pair_renames_by_identity(&removed, &added) {
        renames.insert(to, from);
    }

    renames
}

// Pair a removed with an added path when they are the only two files in the
// batch sharing a (size, mtime) — a rename preserves both exactly. Uniqueness
// on both sides is what stops bulk operations from cross-wiring histories.
fn pair_renames_by_identity(
    removed: &[(PathBuf, FileIdentity)],
    added: &[(PathBuf, FileIdentity)],
) -> Vec<(PathBuf, PathBuf)> {
    if removed.is_empty() || added.is_empty() {
        return Vec::new();
    }

    // `None` marks an identity claimed by more than one distinct path. The OS
    // repeats a path within a batch (FSEvents does routinely), and a repeat is
    // still one candidate, not a collision.
    fn index_by_identity(
        entries: &[(PathBuf, FileIdentity)],
    ) -> ahash::AHashMap<FileIdentity, Option<&Path>> {
        let mut by_identity: ahash::AHashMap<FileIdentity, Option<&Path>> =
            ahash::AHashMap::default();
        for (path, identity) in entries {
            by_identity
                .entry(*identity)
                .and_modify(|slot| {
                    if *slot != Some(path.as_path()) {
                        *slot = None;
                    }
                })
                .or_insert(Some(path.as_path()));
        }
        by_identity
    }

    let sources = index_by_identity(removed);
    let targets = index_by_identity(added);

    targets
        .into_iter()
        .filter_map(|(identity, target)| {
            let target = target?;
            let source = (*sources.get(&identity)?)?;
            Some((source.to_path_buf(), target.to_path_buf()))
        })
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::file_picker::{FilePicker, FilePickerOptions};
    use crate::watch::{WatchEvent, WatchOptions};
    use notify::Event;
    use notify::event::{CreateKind, DataChange, ModifyKind, RemoveKind};
    use std::sync::mpsc;
    use std::time::{Duration, Instant};

    #[test]
    fn recovery_coalesces_until_due_and_stops_on_disconnect() {
        let (tx, rx) = mpsc::channel();
        let mut recovery = None;
        let future = RescanRetry {
            at: Instant::now() + Duration::from_secs(60),
            last: 1,
        };
        let due = RescanRetry {
            at: Instant::now(),
            last: 2,
        };
        for retry in [future, future, due] {
            tx.send(WatchTask::Recover(retry)).unwrap();
        }
        tx.send(WatchTask::Subscribe(PathBuf::new())).unwrap();
        assert!(
            matches!(next_task(&rx, &mut recovery), Some(WatchTask::Recover(r)) if r.last == 2)
        );
        assert!(recovery.is_none());
        assert!(matches!(
            next_task(&rx, &mut recovery),
            Some(WatchTask::Subscribe(_))
        ));
        tx.send(WatchTask::Recover(future)).unwrap();
        drop(tx);
        assert!(next_task(&rx, &mut recovery).is_none());
    }

    #[test]
    fn overflow_admission_is_bounded_without_rejecting_existing_files() {
        let tmp = tempfile::tempdir().unwrap();
        let base = crate::path_utils::canonicalize(tmp.path()).unwrap();
        let mut picker = FilePicker::new(FilePickerOptions {
            base_path: base.to_string_lossy().into_owned(),
            watch: false,
            ..Default::default()
        })
        .unwrap();
        picker.collect_files().unwrap();

        for i in 0..MAX_OVERFLOW_FILES {
            let path = base.join(format!("file-{i}.txt"));
            std::fs::write(&path, "initial").unwrap();
            assert!(picker.handle_create_or_modify(&path).is_some());
        }
        let extra = base.join("extra.txt");
        std::fs::write(&extra, "extra").unwrap();
        assert!(picker.add_new_file(&extra).is_none());
        assert_eq!(picker.get_overflow_files().len(), MAX_OVERFLOW_FILES);

        let existing = base.join("file-0.txt");
        std::fs::write(&existing, "modified content").unwrap();
        assert!(picker.handle_create_or_modify(&existing).is_some());
        assert_eq!(picker.get_overflow_files().len(), MAX_OVERFLOW_FILES);
    }

    #[test]
    fn new_directory_overflow_rescans_every_file() {
        let tmp = tempfile::tempdir().unwrap();
        let base = crate::path_utils::canonicalize(tmp.path()).unwrap();
        let shared_picker = SharedFilePicker::default();
        let mut picker = FilePicker::new(FilePickerOptions {
            base_path: base.to_string_lossy().into_owned(),
            watch: false,
            ..Default::default()
        })
        .unwrap();
        picker.collect_files().unwrap();
        *shared_picker.write().unwrap() = Some(picker);
        shared_picker.rebase_watches(&base);
        let (sender, receiver) = mpsc::channel::<Vec<WatchEvent>>();
        shared_picker
            .watch_registry()
            .subscribe(
                &base,
                "**",
                WatchOptions::default(),
                Box::new(move |_, events| {
                    let _ = sender.send(events.to_vec());
                }),
            )
            .unwrap();

        let dir = base.join("new-directory");
        std::fs::create_dir(&dir).unwrap();
        for i in 0..MAX_OVERFLOW_FILES * 2 {
            std::fs::write(dir.join(format!("file-{i}.txt")), "content").unwrap();
        }
        index_new_directory(
            &dir,
            &base,
            &WatcherOptions::default(),
            &shared_picker,
            &SharedFrecency::noop(),
            &None,
            &crate::scm::ScmBackend::configured().create_worker(Arc::default()),
        );
        {
            let guard = shared_picker.read().unwrap();
            assert!(guard.as_ref().unwrap().get_overflow_files().len() <= MAX_OVERFLOW_FILES);
        }
        let marker = base.join("after-overflow.txt");
        shared_picker.watch_registry().dispatch(
            &base,
            vec![RawWatchEvent {
                path: marker.clone(),
                kind: WatchEventKind::Removed,
                is_ignored: false,
                from: None,
            }],
        );
        let events = receiver.recv_timeout(Duration::from_secs(1)).unwrap();
        assert_eq!(events.len(), 1);
        assert_eq!(events[0].kind, WatchEventKind::Rescan);
        assert_eq!(events[0].path, base);
        let next = receiver.recv_timeout(Duration::from_secs(1)).unwrap();
        assert_eq!(next.len(), 1);
        assert_eq!(next[0].kind, WatchEventKind::Removed);
        assert_eq!(next[0].path, marker);
        assert!(shared_picker.wait_for_indexing_complete(Duration::from_secs(10)));
        let guard = shared_picker.read().unwrap();
        let picker = guard.as_ref().unwrap();
        for i in 0..MAX_OVERFLOW_FILES * 2 {
            assert!(
                picker
                    .get_file_by_path(dir.join(format!("file-{i}.txt")))
                    .is_some()
            );
        }
        assert_eq!(picker.get_overflow_files().len(), 0);
    }

    #[test]
    fn replacement_batch_emits_one_modified_event() {
        let tmp = tempfile::tempdir().unwrap();
        let base = crate::path_utils::canonicalize(tmp.path()).unwrap();
        let path = base.join("file.txt");
        std::fs::write(&path, "before").unwrap();

        let shared_picker = SharedFilePicker::default();
        let shared_frecency = SharedFrecency::noop();
        let mut picker = FilePicker::new(FilePickerOptions {
            base_path: base.to_string_lossy().into_owned(),
            watch: false,
            ..Default::default()
        })
        .unwrap();
        picker.collect_files().unwrap();
        shared_picker.rebase_watches(&base);
        *shared_picker.write().unwrap() = Some(picker);

        let (sender, receiver) = mpsc::channel::<Vec<WatchEvent>>();
        shared_picker
            .watch_registry()
            .subscribe(
                &base,
                "**",
                WatchOptions::default(),
                Box::new(move |_, events| sender.send(events.to_vec()).unwrap()),
            )
            .unwrap();

        std::fs::write(&path, "after").unwrap();
        let now = Instant::now();
        let events = vec![
            DebouncedEvent::new(
                Event::new(EventKind::Remove(RemoveKind::File)).add_path(path.clone()),
                now,
            ),
            DebouncedEvent::new(
                Event::new(EventKind::Create(CreateKind::File)).add_path(path.clone()),
                now,
            ),
            DebouncedEvent::new(
                Event::new(EventKind::Modify(ModifyKind::Data(DataChange::Content)))
                    .add_path(path.clone()),
                now,
            ),
        ];

        handle_debounced_events(
            &WatcherOptions::default(),
            events,
            &base,
            &None,
            &shared_picker,
            &shared_frecency,
            &crate::scm::ScmBackend::configured().create_worker(Arc::default()),
        );

        let received = receiver.recv_timeout(Duration::from_secs(1)).unwrap();
        assert_eq!(received.len(), 1);
        assert_eq!(received[0].path, path);
        assert_eq!(received[0].kind, WatchEventKind::Modified);
    }

    fn identity(size: u64, mtime: u64) -> FileIdentity {
        FileIdentity { size, mtime }
    }

    fn entry(path: &str, size: u64, mtime: u64) -> (PathBuf, FileIdentity) {
        (PathBuf::from(path), identity(size, mtime))
    }

    #[test]
    fn unique_size_and_mtime_pairs_as_a_rename() {
        let pairs = pair_renames_by_identity(
            &[entry("/w/old.rs", 120, 1_700_000_000)],
            &[entry("/w/new.rs", 120, 1_700_000_000)],
        );

        assert_eq!(
            pairs,
            vec![(PathBuf::from("/w/old.rs"), PathBuf::from("/w/new.rs"))]
        );
    }

    #[test]
    fn ambiguous_identities_are_never_paired() {
        let two_removed = pair_renames_by_identity(
            &[entry("/w/a.rs", 10, 5), entry("/w/b.rs", 10, 5)],
            &[entry("/w/c.rs", 10, 5)],
        );
        assert!(
            two_removed.is_empty(),
            "two removed files sharing an identity are ambiguous: {two_removed:?}"
        );

        let two_added = pair_renames_by_identity(
            &[entry("/w/a.rs", 10, 5)],
            &[entry("/w/b.rs", 10, 5), entry("/w/c.rs", 10, 5)],
        );
        assert!(
            two_added.is_empty(),
            "two added files sharing an identity are ambiguous: {two_added:?}"
        );
    }

    #[test]
    fn a_repeated_path_is_one_candidate_not_a_collision() {
        // FSEvents routinely reports the same path several times per batch.
        let pairs = pair_renames_by_identity(
            &[entry("/w/old.rs", 15, 99), entry("/w/old.rs", 15, 99)],
            &[entry("/w/new.rs", 15, 99), entry("/w/new.rs", 15, 99)],
        );

        assert_eq!(
            pairs,
            vec![(PathBuf::from("/w/old.rs"), PathBuf::from("/w/new.rs"))]
        );
    }

    #[test]
    fn empty_files_are_paired_only_when_unambiguous() {
        let unique = pair_renames_by_identity(&[entry("/w/a", 0, 7)], &[entry("/w/b", 0, 7)]);
        assert_eq!(
            unique,
            vec![(PathBuf::from("/w/a"), PathBuf::from("/w/b"))],
            "a lone empty file still has a usable identity"
        );

        let colliding = pair_renames_by_identity(
            &[entry("/w/a", 0, 7), entry("/w/b", 0, 7)],
            &[entry("/w/c", 0, 7), entry("/w/d", 0, 7)],
        );
        assert!(colliding.is_empty(), "{colliding:?}");
    }

    #[test]
    fn differing_metadata_is_not_a_rename() {
        // git checkout rewrites mtime, so branch switches must never pair.
        let fresh_mtime = pair_renames_by_identity(
            &[entry("/w/old.rs", 120, 1_700_000_000)],
            &[entry("/w/new.rs", 120, 1_700_000_900)],
        );
        assert!(fresh_mtime.is_empty(), "{fresh_mtime:?}");

        let other_size = pair_renames_by_identity(
            &[entry("/w/old.rs", 120, 1_700_000_000)],
            &[entry("/w/new.rs", 121, 1_700_000_000)],
        );
        assert!(other_size.is_empty(), "{other_size:?}");
    }

    #[test]
    fn independent_identities_pair_side_by_side() {
        let pairs = pair_renames_by_identity(
            &[entry("/w/a.rs", 10, 1), entry("/w/b.rs", 20, 2)],
            &[entry("/w/y.rs", 20, 2), entry("/w/x.rs", 10, 1)],
        );

        let mut pairs = pairs;
        pairs.sort();
        assert_eq!(
            pairs,
            vec![
                (PathBuf::from("/w/a.rs"), PathBuf::from("/w/x.rs")),
                (PathBuf::from("/w/b.rs"), PathBuf::from("/w/y.rs")),
            ]
        );
    }

    #[cfg(any(feature = "libgit2", feature = "gitoxide"))]
    #[test]
    fn dotgit_status_filter_matches_worktree_state_changes() {
        let tmp = tempfile::tempdir().unwrap();
        let status = std::process::Command::new("git")
            .args(["init", "--quiet"])
            .current_dir(tmp.path())
            .status()
            .unwrap();
        assert!(status.success());
        let workspace = ScmWorkspace::discover(tmp.path()).unwrap();
        let git_dir = workspace.metadata.clone();
        let repo = Some(workspace);

        let affecting = ["index", "index.lock", "HEAD", "logs/HEAD", "MERGE_HEAD"];
        for p in affecting {
            assert!(
                is_dotgit_change_affecting_status(&git_dir.join(p), &repo),
                "{p} must trigger a git status rescan"
            );
        }

        // Ref-only updates (fetch/push/tags) and commit scratch files must not.
        let non_affecting = [
            "refs/heads/main",
            "refs/heads/main.lock",
            "logs/refs/remotes/origin/main",
            "COMMIT_EDITMSG",
            "packed-refs",
        ];
        for p in non_affecting {
            assert!(
                !is_dotgit_change_affecting_status(&git_dir.join(p), &repo),
                "{p} must NOT trigger a git status rescan"
            );
        }

        // Worktree paths outside .git never match.
        assert!(!is_dotgit_change_affecting_status(
            &tmp.path().join("src/main.rs"),
            &repo
        ));
        assert!(!is_dotgit_change_affecting_status(
            &git_dir.join("index"),
            &None
        ));
    }

    #[test]
    fn cache_named_ancestor_does_not_hide_watched_project() {
        let tmp = tempfile::tempdir().unwrap();
        let base = tmp.path().join(".cache/project");
        std::fs::create_dir_all(&base).unwrap();
        let mut filter = IgnoreFilter::new(
            &base,
            None,
            None,
            false,
            Arc::new(crate::ignore::IgnoreOverlay::default().compile(&base)),
            false,
        );

        assert!(!filter.is_ignored(&base.join("src/main.rs"), false));
        assert!(filter.is_ignored(&base.join("src/.cache/state"), false));
    }
}
