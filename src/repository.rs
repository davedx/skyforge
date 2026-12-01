//! Native notifications wake one background scanner; there is no idle polling.
use eframe::egui;
use notify::{Event, EventKind, RecursiveMode, Watcher};
use std::{
    collections::BTreeMap,
    path::{Path, PathBuf},
    sync::{
        atomic::{AtomicBool, Ordering},
        mpsc::{self, Receiver, SyncSender},
        Arc, Mutex,
    },
    time::{Duration, Instant},
};

#[cfg(not(target_os = "macos"))]
use std::collections::HashSet;

const QUIET: Duration = Duration::from_millis(150);
const MAX_DELAY: Duration = Duration::from_millis(500);
/// Files listed per repository. When a tree has more, the deepest are omitted,
/// so one huge folder cannot hide its siblings or the root's own files.
const MAX_FILES: usize = 100_000;
/// Bounds the work of a single scan in pathologically large trees.
const MAX_VISITED: usize = 250_000;

pub struct Snapshot {
    pub files: Vec<PathBuf>,
    pub directories: Vec<PathBuf>,
    /// Built here rather than on the UI thread, which large trees would stall.
    pub tree: FileNode,
    pub error: Option<String>,
}

#[derive(Default)]
pub struct FileNode {
    pub path: PathBuf,
    pub is_directory: bool,
    pub children: BTreeMap<String, FileNode>,
}

impl FileNode {
    pub fn build(root: &Path, files: &[PathBuf], directories: &[PathBuf]) -> Self {
        let mut tree = Self::default();
        for (path, is_directory) in files
            .iter()
            .map(|p| (p, false))
            .chain(directories.iter().map(|p| (p, true)))
        {
            let Ok(relative) = path.strip_prefix(root) else {
                continue;
            };
            let mut node = &mut tree;
            let mut absolute = root.to_path_buf();
            for component in relative.components() {
                let name = component.as_os_str().to_string_lossy().into_owned();
                absolute.push(&name);
                node.is_directory = true;
                node = node.children.entry(name).or_default();
                node.path = absolute.clone();
            }
            node.is_directory |= is_directory;
        }
        tree
    }
}

pub struct RepositoryWatch {
    pub root: PathBuf,
    trigger: SyncSender<()>,
    stopped: Arc<AtomicBool>,
    latest: Arc<Mutex<Option<Snapshot>>>,
}

impl RepositoryWatch {
    pub fn new(root: PathBuf, ctx: egui::Context) -> Self {
        // A single pending signal coalesces even very large checkout bursts.
        let (trigger, rx) = mpsc::sync_channel(1);
        let stopped = Arc::new(AtomicBool::new(false));
        let latest = Arc::new(Mutex::new(None));
        let watch = Self {
            root,
            trigger,
            stopped,
            latest,
        };
        let root = watch.root.clone();
        let trigger = watch.trigger.clone();
        let stopped = watch.stopped.clone();
        let latest = watch.latest.clone();
        std::thread::spawn(move || run(root, ctx, trigger, rx, stopped, latest));
        watch
    }

    pub fn refresh(&self) {
        let _ = self.trigger.try_send(());
    }

    pub fn take(&self) -> Option<Snapshot> {
        self.latest.lock().unwrap().take()
    }
}

impl Drop for RepositoryWatch {
    fn drop(&mut self) {
        self.stopped.store(true, Ordering::Relaxed);
        self.refresh(); // Wake the worker so it releases its native watches.
    }
}

fn relevant(root: &Path, event: &Event) -> bool {
    if event.need_rescan() {
        return true;
    }
    if matches!(event.kind, EventKind::Access(_)) {
        return false;
    }
    event.paths.iter().any(|path| {
        let Ok(relative) = path.strip_prefix(root) else {
            return false;
        };
        if relative.components().any(|part| {
            let name = part.as_os_str().to_string_lossy();
            matches!(
                name.as_ref(),
                "target" | "node_modules" | ".git" | ".harness"
            )
        }) {
            return false;
        }
        // Content changes also wake the GUI so its open editor can refresh,
        // even when the repository's list of paths has not changed.
        true
    })
}

fn run(
    root: PathBuf,
    ctx: egui::Context,
    trigger: SyncSender<()>,
    rx: Receiver<()>,
    stopped: Arc<AtomicBool>,
    latest: Arc<Mutex<Option<Snapshot>>>,
) {
    let event_root = root.clone();
    #[cfg(not(target_os = "macos"))]
    let trigger_rescan = trigger.clone();
    let mut error = None;
    let mut watcher = match notify::recommended_watcher(move |event: notify::Result<Event>| {
        if event
            .as_ref()
            .map_or(true, |event| relevant(&event_root, event))
        {
            let _ = trigger.try_send(());
        }
    }) {
        Ok(watcher) => Some(watcher),
        Err(e) => {
            error = Some(e.to_string());
            None
        }
    };
    #[cfg(not(target_os = "macos"))]
    let mut watched = HashSet::new();
    // FSEvents handles a recursive root efficiently. Other backends subscribe
    // only to visible directories, avoiding watches throughout build outputs.
    if let Some(watcher) = &mut watcher {
        #[cfg(target_os = "macos")]
        let mode = RecursiveMode::Recursive;
        #[cfg(not(target_os = "macos"))]
        let mode = RecursiveMode::NonRecursive;
        match watcher.watch(&root, mode) {
            Ok(()) => {
                #[cfg(not(target_os = "macos"))]
                watched.insert(root.clone());
            }
            Err(e) => error = Some(e.to_string()),
        }
    }
    loop {
        if stopped.load(Ordering::Relaxed) {
            return;
        }
        #[cfg(not(target_os = "macos"))]
        let mut directories = HashSet::new();
        let mut files = Vec::new();
        let mut visible_directories = Vec::new();
        for (visited, entry) in ignore::WalkBuilder::new(&root)
            .hidden(false)
            .max_depth(Some(25))
            .filter_entry(|e| {
                !matches!(
                    e.file_name().to_str(),
                    Some("target" | "node_modules" | ".git" | ".harness")
                )
            })
            .build()
            .filter_map(Result::ok)
            .enumerate()
        {
            if stopped.load(Ordering::Relaxed) {
                return;
            }
            if visited == MAX_VISITED {
                break;
            }
            if entry.file_type().is_some_and(|kind| kind.is_dir()) {
                if entry.path() != root {
                    visible_directories.push((entry.depth(), entry.path().to_owned()));
                }
                #[cfg(not(target_os = "macos"))]
                {
                    let directory = entry.path().to_owned();
                    directories.insert(directory);
                }
            } else if entry.file_type().is_some_and(|kind| kind.is_file()) {
                files.push((entry.depth(), entry.into_path()));
            }
        }
        let (files, visible_directories) = shallowest(files, visible_directories);
        #[cfg(not(target_os = "macos"))]
        {
            for directory in watched.difference(&directories) {
                if let Some(watcher) = &mut watcher {
                    let _ = watcher.unwatch(directory);
                }
            }
            watched.retain(|directory| directories.contains(directory));
            // Remove obsolete paths first: a renamed directory can retain the
            // same native watch descriptor under its new name.
            let mut added = false;
            for directory in &directories {
                if !watched.contains(directory) {
                    if let Some(watcher) = &mut watcher {
                        match watcher.watch(directory, RecursiveMode::NonRecursive) {
                            Ok(()) => {
                                watched.insert(directory.clone());
                                added = true;
                            }
                            Err(e) => error = Some(e.to_string()),
                        }
                    }
                }
            }
            // Reconcile once after subscribing to close the setup/scan gap.
            if added {
                let _ = trigger_rescan.try_send(());
            }
        }
        let tree = FileNode::build(&root, &files, &visible_directories);
        *latest.lock().unwrap() = Some(Snapshot {
            files,
            directories: visible_directories,
            tree,
            error: error.take(),
        });
        ctx.request_repaint();
        if rx.recv().is_err() {
            return;
        }
        // Limit both the quiet period and total delay, so sustained changes
        // cannot postpone updates indefinitely. Events during a scan stay queued.
        let began = Instant::now();
        while !stopped.load(Ordering::Relaxed) {
            let remaining = MAX_DELAY.saturating_sub(began.elapsed());
            if remaining.is_zero() || rx.recv_timeout(QUIET.min(remaining)).is_err() {
                break;
            }
        }
    }
}

/// Keeps at most `MAX_FILES` files, preferring shallow ones, and drops
/// directories deeper than any kept file. Returns both lists sorted by path.
fn shallowest(
    mut files: Vec<(usize, PathBuf)>,
    directories: Vec<(usize, PathBuf)>,
) -> (Vec<PathBuf>, Vec<PathBuf>) {
    let mut deepest = usize::MAX;
    if files.len() > MAX_FILES {
        files.select_nth_unstable_by(MAX_FILES - 1, |a, b| a.cmp(b));
        files.truncate(MAX_FILES);
        deepest = files.iter().map(|(depth, _)| *depth).max().unwrap_or(0);
    }
    let mut files: Vec<_> = files.into_iter().map(|(_, path)| path).collect();
    let mut directories: Vec<_> = directories
        .into_iter()
        .filter(|(depth, _)| *depth < deepest)
        .map(|(_, path)| path)
        .collect();
    files.sort_unstable();
    directories.sort_unstable();
    (files, directories)
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::process::Command;

    struct Temp(PathBuf);
    impl Temp {
        fn new() -> Self {
            let root = std::env::temp_dir().join(format!("harness-watch-{}", uuid::Uuid::new_v4()));
            std::fs::create_dir_all(&root).unwrap();
            Self(root.canonicalize().unwrap())
        }
    }
    impl Drop for Temp {
        fn drop(&mut self) {
            let _ = std::fs::remove_dir_all(&self.0);
        }
    }

    fn git(root: &Path, args: &[&str]) {
        let output = Command::new("git")
            .arg("-C")
            .arg(root)
            .args(args)
            .env("GIT_CONFIG_NOSYSTEM", "1")
            .env("GIT_CONFIG_GLOBAL", "/dev/null")
            .env("GIT_AUTHOR_NAME", "Skyforge test")
            .env("GIT_AUTHOR_EMAIL", "test@example.com")
            .env("GIT_COMMITTER_NAME", "Skyforge test")
            .env("GIT_COMMITTER_EMAIL", "test@example.com")
            .output()
            .unwrap();
        assert!(
            output.status.success(),
            "git {args:?}: {}",
            String::from_utf8_lossy(&output.stderr)
        );
    }

    fn wait_for(watch: &RepositoryWatch, expected: &[&str]) {
        let mut expected: Vec<_> = expected.iter().map(|path| watch.root.join(path)).collect();
        expected.sort_unstable();
        let began = Instant::now();
        let mut last = None;
        while began.elapsed() < Duration::from_secs(10) {
            if let Some(snapshot) = watch.take() {
                assert!(snapshot.error.is_none(), "{:?}", snapshot.error);
                if snapshot.files == expected {
                    return;
                }
                last = Some(snapshot.files);
            }
            std::thread::sleep(Duration::from_millis(20));
        }
        panic!("Expected {expected:?}, last snapshot: {last:?}");
    }

    #[test]
    fn truncation_keeps_shallow_entries_from_after_a_huge_folder() {
        let root = PathBuf::from("/project");
        // Depth-first order: a huge vendored folder is walked before its siblings.
        let mut files: Vec<_> = (0..MAX_FILES + 5)
            .map(|i| (3, root.join(format!("huge/vendor/{i}.js"))))
            .collect();
        files.push((1, root.join("notes.docx")));
        files.push((2, root.join("app/main.rs")));
        let directories = vec![
            (1, root.join("huge")),
            (2, root.join("huge/vendor")),
            (1, root.join("app")),
            (3, root.join("huge/vendor/nested")),
        ];
        let (files, directories) = shallowest(files, directories);
        assert_eq!(files.len(), MAX_FILES);
        assert!(files.contains(&root.join("notes.docx")));
        assert!(files.contains(&root.join("app/main.rs")));
        assert_eq!(
            directories,
            [
                root.join("app"),
                root.join("huge"),
                root.join("huge/vendor")
            ]
        );
    }

    #[test]
    #[cfg_attr(
        target_os = "macos",
        ignore = "Requires native FSEvents delivery outside the macOS agent sandbox"
    )]
    fn terminal_git_pull_and_nested_changes_refresh_without_manual_scan() {
        let temp = Temp::new();
        let source = temp.0.join("source");
        let project = temp.0.join("checkout");
        std::fs::create_dir(&source).unwrap();
        git(&source, &["init", "-b", "main"]);
        std::fs::write(source.join("old.txt"), "old").unwrap();
        git(&source, &["add", "."]);
        git(&source, &["commit", "-m", "initial"]);
        git(
            &temp.0,
            &["clone", source.to_str().unwrap(), project.to_str().unwrap()],
        );
        let watch = RepositoryWatch::new(project.clone(), egui::Context::default());
        wait_for(&watch, &["old.txt"]);

        std::fs::create_dir_all(source.join("src/nested")).unwrap();
        std::fs::write(source.join("src/nested/new.txt"), "new").unwrap();
        git(&source, &["mv", "old.txt", "renamed.txt"]);
        git(&source, &["add", "."]);
        git(&source, &["commit", "-m", "new directory and rename"]);
        git(&project, &["pull", "--ff-only"]);
        wait_for(&watch, &["renamed.txt", "src/nested/new.txt"]);

        // The newly discovered directory must itself remain watched.
        std::fs::write(project.join("src/nested/later.txt"), "later").unwrap();
        std::fs::remove_file(project.join("renamed.txt")).unwrap();
        wait_for(&watch, &["src/nested/later.txt", "src/nested/new.txt"]);
        std::fs::rename(project.join("src"), project.join("lib")).unwrap();
        wait_for(&watch, &["lib/nested/later.txt", "lib/nested/new.txt"]);
        std::fs::remove_dir_all(project.join("lib")).unwrap();
        wait_for(&watch, &[]);
    }

    #[test]
    fn refresh_keeps_empty_directories_separate_from_files() {
        let temp = Temp::new();
        std::fs::create_dir_all(temp.0.join("empty/nested")).unwrap();
        std::fs::write(temp.0.join("file.txt"), "contents").unwrap();
        let watch = RepositoryWatch::new(temp.0.clone(), egui::Context::default());
        for _ in 0..2 {
            watch.refresh();
            let began = Instant::now();
            let snapshot = loop {
                if let Some(snapshot) = watch.take() {
                    break snapshot;
                }
                assert!(
                    began.elapsed() < Duration::from_secs(10),
                    "Scanner did not finish"
                );
                std::thread::sleep(Duration::from_millis(20));
            };
            assert!(snapshot.error.is_none(), "{:?}", snapshot.error);
            assert_eq!(snapshot.files, vec![temp.0.join("file.txt")]);
            assert_eq!(
                snapshot.directories,
                vec![temp.0.join("empty"), temp.0.join("empty/nested")]
            );
        }
    }

    #[test]
    fn refresh_reconciles_ignore_rules_and_newly_visible_directories() {
        let temp = Temp::new();
        git(&temp.0, &["init"]);
        std::fs::create_dir_all(temp.0.join("generated/nested")).unwrap();
        std::fs::write(temp.0.join("generated/nested/a.txt"), "a").unwrap();
        std::fs::create_dir(temp.0.join(".vitepress")).unwrap();
        std::fs::write(temp.0.join(".vitepress/config.ts"), "export default {}").unwrap();
        std::fs::write(temp.0.join(".env"), "EXAMPLE=value").unwrap();
        std::fs::write(temp.0.join(".gitignore"), "generated/\n").unwrap();
        let watch = RepositoryWatch::new(temp.0.clone(), egui::Context::default());
        let dotfiles = [".env", ".gitignore", ".vitepress/config.ts"];
        wait_for(&watch, &dotfiles);
        std::fs::write(temp.0.join(".gitignore"), "").unwrap();
        watch.refresh();
        let mut expected = dotfiles.to_vec();
        expected.push("generated/nested/a.txt");
        wait_for(&watch, &expected);
        std::fs::write(temp.0.join("generated/nested/b.txt"), "b").unwrap();
        watch.refresh();
        expected.push("generated/nested/b.txt");
        wait_for(&watch, &expected);
        std::fs::write(temp.0.join(".gitignore"), "generated/\n").unwrap();
        watch.refresh();
        wait_for(&watch, &dotfiles);
    }

    #[test]
    fn filters_access_and_build_output_but_keeps_content_edits_renames_and_rescans() {
        use notify::event::{AccessKind, DataChange, ModifyKind, RenameMode};
        let root = Path::new("/workspace");
        let event = |kind, path: &str| Event::new(kind).add_path(root.join(path));
        assert!(!relevant(
            root,
            &event(EventKind::Access(AccessKind::Read), "src/main.rs")
        ));
        assert!(relevant(
            root,
            &event(
                EventKind::Modify(ModifyKind::Data(DataChange::Content)),
                "src/main.rs"
            )
        ));
        for path in [
            "target/debug/build",
            "node_modules/pkg/index.js",
            ".git/index",
            ".harness/state",
        ] {
            assert!(!relevant(root, &event(EventKind::Any, path)));
        }
        for path in [".env", ".vitepress/config.ts", "src/.config/settings.json"] {
            assert!(relevant(root, &event(EventKind::Any, path)));
        }
        assert!(relevant(
            root,
            &event(
                EventKind::Modify(ModifyKind::Name(RenameMode::Both)),
                "src/main.rs"
            )
        ));
        assert!(relevant(
            root,
            &event(
                EventKind::Modify(ModifyKind::Data(DataChange::Content)),
                ".gitignore"
            )
        ));
        assert!(relevant(
            root,
            &Event::new(EventKind::Other).set_flag(notify::event::Flag::Rescan)
        ));
    }
}
