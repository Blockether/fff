use std::fs;
use std::path::Path;
use std::time::{Duration, SystemTime};

use fff_search::file_picker::{FFFMode, FilePicker, FilePickerOptions};
use fff_search::{SharedFilePicker, SharedFrecency};
use tempfile::TempDir;

const WAIT: Duration = Duration::from_secs(30);

fn names(shared_picker: &SharedFilePicker) -> Vec<String> {
    let guard = shared_picker.read().unwrap();
    let picker = guard.as_ref().unwrap();
    let files = picker.get_files().iter().filter(|file| !file.is_deleted());
    let mut names: Vec<_> = files.map(|file| file.relative_path(picker)).collect();
    names.sort();
    names
}

fn size(shared_picker: &SharedFilePicker, path: &Path) -> u64 {
    let guard = shared_picker.read().unwrap();
    guard.as_ref().unwrap().get_file_by_path(path).unwrap().size
}

/// No watcher runs here, so only the call can bring the changes into the index.
#[test]
fn a_query_after_the_call_sees_every_change() {
    let tmp = TempDir::new().unwrap();
    let base = tmp.path().canonicalize().unwrap();
    fs::create_dir_all(base.join("src/empty")).unwrap();
    fs::create_dir_all(base.join("target")).unwrap();
    fs::write(base.join(".ignore"), "target\n").unwrap();
    for name in ["src/edit.rs", "src/gone.rs", "src/old.rs", "target/a.rs"] {
        fs::write(base.join(name), "fn a() {}\n").unwrap();
    }
    // An old file outside the tree keeps its time when it moves in.
    let outside = TempDir::new_in(base.parent().unwrap()).unwrap();
    let moved = outside.path().join("moved.rs");
    fs::write(&moved, "fn moved() {}\n").unwrap();
    let hour_ago = SystemTime::now() - Duration::from_secs(3600);
    let file = fs::File::options().write(true).open(&moved).unwrap();
    file.set_modified(hour_ago).unwrap();
    drop(file);

    let shared_picker = SharedFilePicker::default();
    let frecency = SharedFrecency::noop();
    FilePicker::new_with_shared_state(
        shared_picker.clone(),
        frecency.clone(),
        FilePickerOptions {
            base_path: base.to_string_lossy().to_string(),
            enable_mmap_cache: false,
            mode: FFFMode::Ai,
            watch: false,
            ..Default::default()
        },
    )
    .unwrap();
    assert!(shared_picker.wait_for_indexing_complete(WAIT));
    let before = names(&shared_picker);
    assert!(before.contains(&"src/gone.rs".to_owned()), "{before:?}");

    let since = SystemTime::now();
    fs::write(base.join("top.rs"), "fn top() {}\n").unwrap();
    fs::write(base.join("src/edit.rs"), "fn edited() {}\n").unwrap();
    fs::write(base.join("src/empty/new.rs"), "fn new() {}\n").unwrap();
    fs::create_dir_all(base.join("lib/deep")).unwrap();
    fs::write(base.join("lib/deep/b.rs"), "fn b() {}\n").unwrap();
    fs::write(base.join("target/b.rs"), "fn b() {}\n").unwrap();
    fs::remove_file(base.join("src/gone.rs")).unwrap();
    fs::rename(&moved, base.join("src/moved.rs")).unwrap();

    assert!(shared_picker.refresh_changed(&frecency, since, WAIT));
    let after = names(&shared_picker);
    for name in [
        "top.rs",
        "src/empty/new.rs",
        "lib/deep/b.rs",
        "src/moved.rs",
    ] {
        assert!(after.contains(&name.to_owned()), "{name} not in {after:?}");
    }
    assert!(!after.contains(&"src/gone.rs".to_owned()), "{after:?}");
    assert!(
        !after.iter().any(|name| name.starts_with("target")),
        "{after:?}"
    );
    assert_eq!(size(&shared_picker, &base.join("src/edit.rs")), 15);
}
