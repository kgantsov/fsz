use ignore::{WalkBuilder, WalkState};
use std::collections::{HashMap, HashSet};
use std::ffi::OsString;
use std::io;
use std::os::unix::fs::MetadataExt;
use std::path::{Path, PathBuf};
use std::sync::mpsc;

/// Which notion of "size" the tree totals up. Both are captured per file
/// during the scan, so switching between them afterward is a cheap in-memory
/// recompute — no rescan (see [`Tree::toggle_mode`]).
#[derive(Clone, Copy, PartialEq, Eq, Default, clap::ValueEnum)]
pub enum SizeMode {
    /// Logical size (`st_size` / `len()`): the bytes the file *contains*.
    Apparent,
    /// On-disk footprint (`st_blocks` × 512): the blocks actually allocated,
    /// which for many small files rounds up well past the apparent size.
    #[default]
    Allocated,
}

impl SizeMode {
    /// Lower-case name shown in the header and used as the CLI value.
    pub fn label(self) -> &'static str {
        match self {
            SizeMode::Apparent => "apparent",
            SizeMode::Allocated => "allocated",
        }
    }

    /// The other mode — used to flip on the interactive toggle.
    fn toggled(self) -> SizeMode {
        match self {
            SizeMode::Apparent => SizeMode::Allocated,
            SizeMode::Allocated => SizeMode::Apparent,
        }
    }
}

/// A running snapshot of scan progress, handed to `Tree::build`'s callback.
/// `Copy` so it can be passed by value cheaply on every entry.
#[derive(Clone, Copy, Default)]
pub struct Progress {
    /// Entries seen so far (files *and* directories).
    pub entries: u64,
    /// Deduplicated bytes counted so far — tracks the eventual grand total.
    pub bytes: u64,
}

/// What a worker reports about one file. Directories report nothing.
struct FileMeta {
    /// `(dev, ino)`, the filesystem's identity for this file, so a file seen
    /// more than once is counted once.
    ///
    /// This must be captured for *every* file, including `nlink == 1`. The
    /// link count only describes hardlinks, and hardlinks aren't the only way
    /// one file shows up twice in a single walk: on macOS, `/Users` and
    /// `/System/Volumes/Data/Users` are the same directory inode (an APFS
    /// firmlink), so scanning `/` reaches every file on the data volume by two
    /// paths, each reporting `nlink == 1`. Filtering on the link count double
    /// counts the entire volume.
    id: (u64, u64),
    /// Logical bytes (`st_size`).
    apparent: u64,
    /// On-disk bytes (`st_blocks` x 512).
    allocated: u64,
}

/// How many walked entries may queue ahead of the single-threaded fold. The
/// walk is parallel and the fold is not, so an unbounded channel lets millions
/// of records pile up on a large volume — memory that never appears in the
/// finished tree.
const CHANNEL_BOUND: usize = 64 * 1024;

/// A single filesystem entry (file or directory) in the arena.
///
/// Nodes reference each other by their index into `Tree::nodes`, never by
/// pointer or path — that's what keeps navigation cheap and the store
/// contiguous. `name` is only the final path component; reconstruct a full
/// path by walking `parent` links when you actually need it.
pub struct Node {
    pub name: OsString,
    /// This entry's own apparent bytes (`st_size`), or 0 for a directory.
    pub own_apparent: u64,
    /// This entry's own allocated bytes (`st_blocks` × 512), or 0 for a
    /// directory. Both are stored so the mode can flip without a rescan.
    pub own_allocated: u64,
    /// The current mode's own size plus every descendant's, for the active
    /// [`SizeMode`]. Filled in post-order and recomputed on a mode change.
    pub total_size: u64,
    pub children: Vec<usize>,
    /// `None` only for the root. The TUI navigates "up" through it.
    pub parent: Option<usize>,
}

impl Node {
    /// A node is a directory if it has children. Empty directories look like
    /// files here, which is fine: there's nothing to descend into either way.
    pub fn is_dir(&self) -> bool {
        !self.children.is_empty()
    }

    /// This node's own size under `mode`.
    fn own_size(&self, mode: SizeMode) -> u64 {
        match mode {
            SizeMode::Apparent => self.own_apparent,
            SizeMode::Allocated => self.own_allocated,
        }
    }
}

/// Arena-backed tree: all nodes live in one `Vec`, addressed by `usize`.
pub struct Tree {
    pub nodes: Vec<Node>,
    /// Maps a *directory* path to its node index. Files are left out: nothing
    /// ever interns a child of a leaf, and on a whole-volume scan leaves are
    /// the bulk of the entries. Freed at the end of [`Tree::build`] — the hot
    /// interactive path uses indices and never touches this.
    index: HashMap<PathBuf, usize>,
    root: PathBuf,
    pub root_idx: usize,
    /// Which size the totals currently reflect. Flip with [`Tree::toggle_mode`].
    mode: SizeMode,
}

impl Tree {
    /// Build the tree, invoking `on_progress` as entries stream in from the
    /// walk. `on_progress` receives a running [`Progress`] snapshot; it fires
    /// once per entry (potentially millions of times), so a caller that draws
    /// to the screen must throttle itself.
    pub fn build(root: &Path, mode: SizeMode, mut on_progress: impl FnMut(Progress)) -> Self {
        let mut tree = Tree {
            nodes: Vec::new(),
            index: HashMap::new(),
            root: root.to_path_buf(),
            root_idx: 0,
            mode,
        };

        // Ensure the root node exists even if the path is empty/unreadable.
        tree.root_idx = tree.intern(root, false);

        // Phase 1 — walk in parallel on a dedicated thread. This is the
        // I/O-bound half (directory reads and a `stat` per entry), so we let
        // `ignore`'s worker pool saturate the disk. Workers only ship raw
        // records over a channel; they touch no shared tree state, so there's
        // no lock on the hot path. Running the walk off the main thread lets
        // Phase 2 fold records *as they arrive*, which is what makes live
        // progress possible — otherwise the whole walk would finish before the
        // caller heard a thing.
        let (tx, rx) = mpsc::sync_channel::<(PathBuf, Option<FileMeta>)>(CHANNEL_BOUND);
        let walk_root = root.to_path_buf();
        let walker = std::thread::spawn(move || {
            WalkBuilder::new(&walk_root)
                .standard_filters(false)
                .build_parallel()
                .run(|| {
                    let tx = tx.clone();
                    Box::new(move |result| {
                        if let Ok(entry) = result {
                            // Dirs send None. Both sizes ride along so the mode
                            // can flip later without re-walking the filesystem:
                            // apparent is `len()` (`st_size`), allocated is the
                            // 512-byte blocks actually on disk (`st_blocks`).
                            let file = entry.metadata().ok().and_then(|m| {
                                m.is_file().then(|| FileMeta {
                                    id: (m.dev(), m.ino()),
                                    apparent: m.len(),
                                    allocated: m.blocks() * 512,
                                })
                            });
                            let _ = tx.send((entry.path().to_path_buf(), file));
                        }
                        WalkState::Continue
                    })
                });
            // Every `tx` clone drops as the pool winds down; the last one drops
            // here when the closure returns, which is what ends the `rx` loop.
        });

        // One key per distinct file, which is the point: see [`FileMeta::id`]
        // for why this can't be narrowed to multiply-linked files.
        let mut seen: HashSet<(u64, u64)> = HashSet::new();
        let mut progress = Progress::default();
        for (path, file) in rx {
            let idx = tree.intern(&path, file.is_some());
            progress.entries += 1;
            if let Some(meta) = file
                && seen.insert(meta.id)
            {
                tree.nodes[idx].own_apparent = meta.apparent;
                tree.nodes[idx].own_allocated = meta.allocated;
                progress.bytes += match mode {
                    SizeMode::Apparent => meta.apparent,
                    SizeMode::Allocated => meta.allocated,
                };
            }
            on_progress(progress);
        }
        // The walk is drained; joining surfaces any panic from a worker thread.
        let _ = walker.join();

        // The path map has done its job, and on a large scan it's the single
        // biggest allocation in the process — a full second copy of every
        // directory path, plus table overhead. Hand it back before the TUI
        // takes over, since nothing reads it again.
        tree.index = HashMap::new();

        tree.compute_totals(tree.root_idx);
        tree
    }

    /// Return the index for `path`, creating the node (and any missing
    /// ancestors up to the root) on first sight. Order-independent, so it
    /// doesn't rely on the walker's traversal order.
    ///
    /// `is_file` marks a leaf, which is recorded in the arena but kept out of
    /// the path index — the walk reports each file exactly once and nothing
    /// looks a file up afterwards.
    fn intern(&mut self, path: &Path, is_file: bool) -> usize {
        if let Some(&idx) = self.index.get(path) {
            return idx;
        }

        // The root is the recursion's base case; every other node interns its
        // parent first so the child link can be attached.
        let parent = if path == self.root {
            None
        } else {
            match path.parent() {
                Some(p) if !p.as_os_str().is_empty() => Some(self.intern(p, false)),
                _ => None,
            }
        };

        let name = path
            .file_name()
            .map(OsString::from)
            .unwrap_or_else(|| path.as_os_str().to_os_string());

        let idx = self.nodes.len();
        self.nodes.push(Node {
            name,
            own_apparent: 0,
            own_allocated: 0,
            total_size: 0,
            children: Vec::new(),
            parent,
        });
        // Ancestors are interned through the index, so only non-leaves need a
        // key. The root is always indexed: `build` interns it with
        // `is_file = false` before the walk, which is what lets a file given
        // directly on the command line match its own walk entry.
        if !is_file {
            self.index.insert(path.to_path_buf(), idx);
        }

        if let Some(p) = parent {
            self.nodes[p].children.push(idx);
        }
        idx
    }

    /// Post-order pass: a node's total is its own size plus the totals of all
    /// its children. Returns the subtotal so the parent can accumulate it.
    ///
    /// NOTE: recursive, so depth is bounded by filesystem depth. Fine for now;
    /// swap for an explicit stack if it ever overflows on pathological trees.
    fn compute_totals(&mut self, idx: usize) -> u64 {
        let mut total = self.nodes[idx].own_size(self.mode);
        let child_count = self.nodes[idx].children.len();
        for k in 0..child_count {
            let child = self.nodes[idx].children[k];
            total += self.compute_totals(child);
        }
        self.nodes[idx].total_size = total;
        total
    }

    /// The size mode the totals currently reflect.
    pub fn mode(&self) -> SizeMode {
        self.mode
    }

    /// Flip between apparent and allocated size and recompute every
    /// `total_size` from the already-captured per-node sizes. Purely
    /// in-memory — no filesystem access — so it's effectively instant.
    pub fn toggle_mode(&mut self) {
        self.mode = self.mode.toggled();
        self.compute_totals(self.root_idx);
    }

    /// A node's children, largest total first — the order the TUI lists them.
    pub fn children_by_size(&self, idx: usize) -> Vec<usize> {
        let mut children = self.nodes[idx].children.clone();
        children.sort_by(|&a, &b| self.nodes[b].total_size.cmp(&self.nodes[a].total_size));
        children
    }

    /// Unlink `idx` from its parent and subtract its `total_size` from every
    /// ancestor, so the bars and header stay correct without a rescan. Call
    /// only after [`remove_path`] reports the path is gone from disk — the two
    /// are split so the slow filesystem half can run on a worker thread.
    ///
    /// The node itself stays in the arena, just unreferenced — indices held
    /// elsewhere remain valid.
    pub fn detach(&mut self, idx: usize) {
        let freed = self.nodes[idx].total_size;
        if let Some(parent) = self.nodes[idx].parent {
            self.nodes[parent].children.retain(|&c| c != idx);
            let mut cur = Some(parent);
            while let Some(i) = cur {
                self.nodes[i].total_size = self.nodes[i].total_size.saturating_sub(freed);
                cur = self.nodes[i].parent;
            }
        }
    }

    /// Reconstruct a node's full path by walking `parent` links back to the
    /// root and rejoining the stored name components.
    ///
    /// The walk stops *at* the root and anchors on the root path as given on
    /// the command line, because a node only stores its final component: the
    /// root node of `fsz docs/x` is named `x`, so rebuilding from names alone
    /// would yield `x/child` — a path resolved against the cwd rather than the
    /// directory actually being scanned.
    pub fn path_of(&self, idx: usize) -> PathBuf {
        let mut parts: Vec<&OsString> = Vec::new();
        let mut cur = Some(idx);
        while let Some(i) = cur {
            if i == self.root_idx {
                break;
            }
            parts.push(&self.nodes[i].name);
            cur = self.nodes[i].parent;
        }
        let mut path = self.root.clone();
        for name in parts.into_iter().rev() {
            path.push(name);
        }
        path
    }
}

/// Remove `path` from disk. Directories go via `remove_dir_all` (contents and
/// all), everything else via `remove_file`; `symlink_metadata` keeps us from
/// following a symlinked directory and deleting its target's contents.
///
/// Free-standing and owning nothing, so it can be handed to a worker thread.
pub fn remove_path(path: &Path) -> io::Result<()> {
    if std::fs::symlink_metadata(path)?.is_dir() {
        std::fs::remove_dir_all(path)
    } else {
        std::fs::remove_file(path)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Build a throwaway directory holding one file and one subdirectory,
    /// returning the root to scan. Callers remove it when they're done.
    fn fixture(at: PathBuf) -> PathBuf {
        let _ = std::fs::remove_dir_all(&at);
        std::fs::create_dir_all(at.join("sub")).unwrap();
        std::fs::write(at.join("file.txt"), vec![b'x'; 4096]).unwrap();
        std::fs::write(at.join("sub/nested.txt"), vec![b'y'; 4096]).unwrap();
        at
    }

    fn child_named(tree: &Tree, parent: usize, name: &str) -> usize {
        tree.nodes[parent]
            .children
            .iter()
            .copied()
            .find(|&c| tree.nodes[c].name == name)
            .expect("child not found")
    }

    /// `path_of` must stay anchored on the root as given, not on the root's
    /// final component — otherwise a multi-component root like `docs/x`
    /// rebuilds as `x/...` and resolves against the cwd instead.
    #[test]
    fn path_of_keeps_multi_component_root_prefix() {
        // Relative and nested, mirroring `fsz target/<dir>/data` from the
        // crate root (where `cargo test` runs).
        let root = fixture(PathBuf::from("target/fsz-test-relative/data"));
        let tree = Tree::build(&root, SizeMode::Allocated, |_| {});

        assert_eq!(tree.path_of(tree.root_idx), root);

        let file = child_named(&tree, tree.root_idx, "file.txt");
        assert_eq!(
            tree.path_of(file),
            PathBuf::from("target/fsz-test-relative/data/file.txt")
        );

        let sub = child_named(&tree, tree.root_idx, "sub");
        let nested = child_named(&tree, sub, "nested.txt");
        assert_eq!(
            tree.path_of(nested),
            PathBuf::from("target/fsz-test-relative/data/sub/nested.txt")
        );

        let _ = std::fs::remove_dir_all("target/fsz-test-relative");
    }

    /// A file reached through two paths must be counted once. A hardlink is
    /// the only aliasing a test can create portably; the case that actually
    /// bit was a firmlinked directory, where both sightings report
    /// `nlink == 1` (see [`FileMeta::id`]).
    #[test]
    fn hardlinked_file_counts_once() {
        let root = fixture(std::env::temp_dir().join("fsz-test-hardlink/data"));
        let plain = Tree::build(&root, SizeMode::Allocated, |_| {});
        let before = plain.nodes[plain.root_idx].total_size;

        std::fs::hard_link(root.join("file.txt"), root.join("sub/link.txt")).unwrap();
        let tree = Tree::build(&root, SizeMode::Allocated, |_| {});

        assert_eq!(
            tree.nodes[tree.root_idx].total_size, before,
            "a second link to an existing file must not add bytes"
        );

        let _ = std::fs::remove_dir_all(root.parent().unwrap());
    }

    /// The same prefix loss broke absolute roots too: `/a/b` rebuilt as `b`.
    #[test]
    fn path_of_keeps_absolute_root_prefix() {
        let root = fixture(std::env::temp_dir().join("fsz-test-absolute/data"));
        let tree = Tree::build(&root, SizeMode::Allocated, |_| {});

        let file = child_named(&tree, tree.root_idx, "file.txt");
        assert_eq!(tree.path_of(file), root.join("file.txt"));

        let _ = std::fs::remove_dir_all(root.parent().unwrap());
    }

    /// Deleting from a multi-component root must hit the file under that root
    /// and shrink every ancestor's total.
    #[test]
    fn delete_resolves_against_the_scanned_root() {
        let root = fixture(std::env::temp_dir().join("fsz-test-delete/data"));
        let mut tree = Tree::build(&root, SizeMode::Allocated, |_| {});

        let sub = child_named(&tree, tree.root_idx, "sub");
        let freed = tree.nodes[sub].total_size;
        let before = tree.nodes[tree.root_idx].total_size;
        assert!(freed > 0, "fixture should have measurable size");

        // Same two steps the TUI performs, worker half first.
        remove_path(&tree.path_of(sub)).unwrap();
        tree.detach(sub);

        assert!(!root.join("sub").exists(), "subdirectory should be gone");
        assert!(root.join("file.txt").exists(), "sibling must survive");
        assert_eq!(tree.nodes[tree.root_idx].total_size, before - freed);
        assert!(!tree.nodes[tree.root_idx].children.contains(&sub));

        let _ = std::fs::remove_dir_all(root.parent().unwrap());
    }
}
