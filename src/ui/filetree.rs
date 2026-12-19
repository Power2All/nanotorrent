// A torrent's file list as a folding tree, flattened into rows: shared by the
// desktop file lists and the web interface, which gets the rows ready-made
// rather than rebuilding them in JavaScript.

/// One row of a flattened file tree.
pub struct TreeRow<'a> {
    /// Position in the list of paths handed in, or `None` for a folder row.
    /// Only real files map back to the torrent's file list, which is what the
    /// include checkboxes and the priority column act on.
    pub index: Option<usize>,
    /// Nesting level, drawn as indentation - Slint has no tree widget.
    pub depth: usize,
    /// The leaf: a file name, or the last component of a folder.
    pub name: &'a str,
    /// A folder's full path, and the key under which "this one is shut" is
    /// remembered. Empty on a file row.
    ///
    /// The full path rather than the leaf, because leaf names repeat - two
    /// seasons each holding a `Subs` folder would otherwise fold together -
    /// and because the details panel rebuilds this list once a second, so a
    /// folder has to be recognisable across a rebuild to stay open.
    pub path: String,
    /// Which ancestor columns still have a guide line running through this
    /// row: bit `l` set means the folder at level `l` has more entries below
    /// this one, so its line carries on down past it.
    ///
    /// A bitmask rather than a `Vec<bool>` per row because this list is
    /// rebuilt once a second and handed straight to the markup, which has no
    /// bit operators and reads it back with a divide - one int marshals far
    /// more cheaply than a nested model would.
    ///
    /// Filled by [`connectors`], not by the tree walk.
    pub guides: u32,
    /// Last entry in its folder, so its connector is an elbow rather than a
    /// tee and the guide stops at it. Filled by [`connectors`].
    pub last: bool,
}

/// Group torrent file paths into a directory tree, flattened back out into
/// rows.
pub fn file_tree<'a>(paths: impl Iterator<Item = &'a str>) -> Vec<TreeRow<'a>> {
    // A BTreeMap so sibling folders come out sorted rather than in whatever
    // order the metainfo happened to use. The empty path sorts first, which
    // puts root-level files above the folders.
    let mut tree: std::collections::BTreeMap<Vec<&str>, Vec<(usize, &str)>> =
        std::collections::BTreeMap::new();
    for (index, path) in paths.enumerate() {
        let mut parts: Vec<&str> = path.split(['/', '\\']).collect();
        let leaf = parts.pop().unwrap_or("");
        tree.entry(parts).or_default().push((index, leaf));
    }

    let mut rows = Vec::new();
    let mut open_dirs: Vec<&str> = Vec::new();
    for (dir, entries) in tree {
        // Emit only the folder components this path does not already share
        // with the previous one, so a deep tree does not repeat its parents.
        let shared = dir
            .iter()
            .zip(open_dirs.iter())
            .take_while(|(a, b)| a == b)
            .count();
        for (depth, name) in dir.iter().enumerate().skip(shared) {
            rows.push(TreeRow {
                index: None,
                depth,
                name,
                path: dir[..=depth].join("/"),
                guides: 0,
                last: false,
            });
        }
        for (index, leaf) in entries {
            rows.push(TreeRow {
                index: Some(index),
                depth: dir.len(),
                name: leaf,
                path: String::new(),
                guides: 0,
                last: false,
            });
        }
        open_dirs = dir;
    }
    connectors(&mut rows);
    rows
}

/// Which icon a file row draws, chosen from its extension.
///
/// Kept in step with `FileGlyph` in app.slint, which draws one shape per
/// value. The matching lives here rather than in the markup because Slint has
/// no string handling worth the name - the answer crosses as an int, and these
/// discriminants are that int, so they must not be renumbered on one side
/// only.
#[derive(Clone, Copy, PartialEq, Eq, Debug, serde::Serialize)]
#[serde(rename_all = "lowercase")]
#[repr(i32)]
pub enum FileKind {
    Generic = 0,
    Video = 1,
    Audio = 2,
    Image = 3,
    Archive = 4,
    Disc = 5,
    Document = 6,
    Subtitle = 7,
    Program = 8,
    Code = 9,
}

/// Pick a file's icon from the end of its name.
///
/// A name with no dot, or a dotfile like `.gitignore` whose whole name is the
/// "extension", falls through to [`FileKind::Generic`] rather than being
/// matched on something that is not a type.
pub fn file_kind(name: &str) -> FileKind {
    let Some((stem, ext)) = name.rsplit_once('.') else {
        return FileKind::Generic;
    };
    if stem.is_empty() {
        return FileKind::Generic;
    }
    match ext.to_ascii_lowercase().as_str() {
        // `ts` is a transport stream here, not TypeScript: this list is read
        // against what actually turns up inside torrents.
        "mkv" | "mp4" | "avi" | "mov" | "wmv" | "m4v" | "mpg" | "mpeg" | "flv" | "webm" | "ts"
        | "m2ts" | "mts" | "vob" | "ogv" | "divx" | "rm" | "rmvb" | "asf" | "3gp" => {
            FileKind::Video
        }
        "mp3" | "flac" | "wav" | "aac" | "ogg" | "oga" | "opus" | "m4a" | "wma" | "alac" | "ape"
        | "aiff" | "aif" | "mid" | "midi" | "mka" | "wv" | "dsf" => FileKind::Audio,
        "jpg" | "jpeg" | "png" | "gif" | "bmp" | "webp" | "tif" | "tiff" | "svg" | "heic"
        | "avif" | "jxl" | "psd" => FileKind::Image,
        "zip" | "rar" | "7z" | "tar" | "gz" | "bz2" | "xz" | "zst" | "tgz" | "tbz" | "cab"
        | "arj" | "ace" | "lzh" | "r00" | "r01" => FileKind::Archive,
        "iso" | "img" | "bin" | "cue" | "mdf" | "mds" | "nrg" | "ccd" => FileKind::Disc,
        "pdf" | "epub" | "mobi" | "azw" | "azw3" | "djvu" | "cbz" | "cbr" | "doc" | "docx"
        | "odt" | "rtf" | "txt" | "md" | "nfo" | "log" | "xls" | "xlsx" | "ods" | "ppt"
        | "pptx" | "odp" => FileKind::Document,
        "srt" | "sub" | "idx" | "ass" | "ssa" | "vtt" | "sup" | "smi" => FileKind::Subtitle,
        "exe" | "msi" | "msix" | "appx" | "bat" | "cmd" | "ps1" | "sh" | "apk" | "dmg" | "deb"
        | "rpm" | "appimage" | "jar" => FileKind::Program,
        "json" | "xml" | "html" | "htm" | "css" | "js" | "py" | "rs" | "c" | "cpp" | "cc" | "h"
        | "hpp" | "java" | "cs" | "go" | "rb" | "php" | "sql" | "yml" | "yaml" | "toml" | "ini"
        | "cfg" | "conf" | "csv" | "tsv" | "db" | "sqlite" => FileKind::Code,
        _ => FileKind::Generic,
    }
}

/// Deepest level that still gets a guide line drawn.
///
/// The mask is 32 bits and a torrent nesting deeper than this has bigger
/// problems than its indentation; rows past it keep their ancestors' lines and
/// simply stop gaining new ones, which beats shifting off the end of the int.
const MAX_GUIDE_DEPTH: usize = 31;

/// Work out each row's connector: which ancestor columns carry a line through
/// it, and whether it is the last of its siblings.
///
/// Both are properties of the whole tree, so this runs before pruning and
/// survives it: folding a folder removes its children from the list but
/// changes nothing about who its own next sibling is, and a row whose ancestor
/// is folded is not on screen to be drawn.
fn connectors(rows: &mut [TreeRow<'_>]) {
    // Backwards: a row has a later sibling if another row at the same depth
    // follows it before anything shallower does. `resize` on the way past is
    // what scopes that to one folder - stepping out to depth d throws away
    // everything deeper, which belonged to the row being left.
    let mut later = vec![false; rows.len()];
    let mut seen: Vec<bool> = Vec::new();
    for (i, row) in rows.iter().enumerate().rev() {
        let depth = row.depth.min(MAX_GUIDE_DEPTH);
        seen.resize(depth + 1, false);
        later[i] = seen[depth];
        seen[depth] = true;
    }

    // Forwards, carrying the mask down: a row inherits its ancestors' columns,
    // then records its own for the rows beneath it.
    let mut mask: u32 = 0;
    for (i, row) in rows.iter_mut().enumerate() {
        let depth = row.depth.min(MAX_GUIDE_DEPTH) as u32;
        // Shifted down one, because a column belongs to the node whose elbow
        // is drawn in it: column `l` carries the chain of the ancestor at depth
        // `l + 1`, and the row's own column, `depth - 1`, is the elbow itself
        // and comes from `last` instead. Reading the ancestor at depth `l`
        // there instead is off by one and shows a folder's line continuing
        // down past its own last child.
        row.guides = match depth {
            0 => 0,
            _ => (mask >> 1) & ((1u32 << (depth - 1)) - 1),
        };
        row.last = !later[i];
        if later[i] {
            mask |= 1u32 << depth;
        } else {
            mask &= !(1u32 << depth);
        }
        // Deeper bits belonged to the subtree just left behind.
        mask &= (1u32 << depth).wrapping_mul(2).wrapping_sub(1);
    }
}

