use std::collections::HashSet;
use std::ops::ControlFlow;
use std::path::{Path, PathBuf};
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use rayon::prelude::*;

use crate::shared::SharedFilePicker;

/// Some file systems keep times in steps of two seconds.
const TIME_STEP: Duration = Duration::from_secs(2);
/// The files to check between two short read locks.
const CHECKED_FILES: usize = 4096;

/// The paths that changed on disk after `time`: files with other content, files that are
/// gone, and entries of a changed directory that the index does not have. Ignored entries
/// are in the result too.
pub(crate) fn changed_since(
    shared_picker: &SharedFilePicker,
    base_path: &Path,
    time: SystemTime,
) -> Vec<PathBuf> {
    let time = time.checked_sub(TIME_STEP).unwrap_or(time);
    let mut changed = new_entries(shared_picker, base_path, time);
    let mut start = 0;
    loop {
        // The size and time that the index has, and the path.
        let files: Vec<(u64, u64, PathBuf)> = match shared_picker.read() {
            Ok(guard) => guard.as_ref().map_or_else(Vec::new, |picker| {
                let files = picker.get_files().get(start..).unwrap_or_default();
                let files = files.iter().take(CHECKED_FILES);
                files
                    .map(|file| {
                        let path = if file.is_deleted() {
                            PathBuf::new()
                        } else {
                            file.absolute_path(picker, base_path)
                        };
                        (file.size, file.modified, path)
                    })
                    .collect()
            }),
            Err(_) => return changed,
        };
        if files.is_empty() {
            return changed;
        }
        start += files.len();
        changed.par_extend(files.into_par_iter().filter_map(|(size, modified, path)| {
            let is_same = path.as_os_str().is_empty()
                || std::fs::metadata(&path).is_ok_and(|metadata| {
                    metadata.len() == size
                        && metadata.modified().is_ok_and(|now| {
                            now < time
                                && now
                                    .duration_since(UNIX_EPOCH)
                                    .is_ok_and(|now| now.as_secs() <= modified)
                        })
                });
            (!is_same).then_some(path)
        }));
    }
}

/// The entries of the directories that changed after `time`, without the ones in the index.
fn new_entries(
    shared_picker: &SharedFilePicker,
    base_path: &Path,
    time: SystemTime,
) -> Vec<PathBuf> {
    let mut dirs = vec![base_path.to_path_buf()];
    if let Ok(guard) = shared_picker.read()
        && let Some(picker) = guard.as_ref()
    {
        picker.for_each_dir(|dir| {
            dirs.push(dir.to_path_buf());
            ControlFlow::Continue(())
        });
    }
    let mut entries: Vec<PathBuf> = dirs
        .par_iter()
        .filter(|dir| {
            std::fs::metadata(dir)
                .and_then(|metadata| metadata.modified())
                .is_ok_and(|modified| modified >= time)
        })
        .flat_map_iter(|dir| std::fs::read_dir(dir).into_iter().flatten().flatten())
        .map(|entry| entry.path())
        .filter(|path| path.file_name().is_none_or(|name| name != ".git"))
        .collect();
    if entries.is_empty() {
        return entries;
    }
    let known: HashSet<&Path> = dirs.iter().map(PathBuf::as_path).collect();
    if let Ok(guard) = shared_picker.read()
        && let Some(picker) = guard.as_ref()
    {
        entries.retain(|path| {
            !known.contains(path.as_path())
                && picker
                    .get_file_by_path(path)
                    .is_none_or(|file| file.is_deleted())
        });
    }
    entries
}
