//! Reading BitTorrent v2 (BEP 52) metainfo, and the merkle arithmetic that
//! verifies a v2 piece.
//!
//! `torrent_create.rs` already *writes* v2 and hybrid torrents. This is the
//! other direction, and the two are deliberately independent implementations
//! of the same spec: the tests at the bottom feed this reader torrents built
//! by that writer, so a mistake in either one shows up as a mismatch rather
//! than cancelling out.
//!
//! # What a v2 piece hash actually is
//!
//! Not a hash of the piece. Each file is split into 16 KiB blocks, each block
//! is SHA-256'd, and those hashes are the leaves of a per-file binary merkle
//! tree padded out to a power of two with all-zero hashes. A *piece* hash is
//! the interior node covering that piece's blocks; the file's `pieces root` is
//! the root of the whole tree. So verifying a piece means re-deriving one
//! subtree root, not hashing bytes - which is why this cannot reuse the v1
//! path at all.
//!
//! Two consequences worth knowing before touching anything here:
//!
//! - The final block of a file is hashed over its **real bytes**, not padded
//!   to 16 KiB. The zero padding happens at the hash level (whole `[0u8; 32]`
//!   leaves), never at the data level.
//! - A file whose data fits in one piece has no entry in `piece layers` at
//!   all; its single piece hash *is* its `pieces root`. Special-cased below,
//!   and easy to get wrong because the padding target changes with it.
//!
//! # Layout
//!
//! v2 aligns every file to a piece boundary - there are no pieces spanning two
//! files, which is the whole point of hashing per file. [`V2Layout`] flattens
//! that into the piece list the engine wants, carrying for each piece the
//! number of REAL bytes in it (a file's last piece is short) and how far to
//! pad when re-deriving its root.

use std::collections::HashMap;

use librqbit_sha1_wrapper::{ISha1, Sha1};

use super::torrent_create::{BLOCK, Ben, BlockHasher, hash_pair, merkle_root, sha1, sha256};
use crate::core::bencode;

/// One file from a v2 `file tree`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct V2File {
    /// Path components relative to the torrent root, already in tree order.
    pub components: Vec<String>,
    pub length: u64,
    /// `None` for empty files, which carry no `pieces root` per BEP 52.
    pub pieces_root: Option<[u8; 32]>,
}

impl V2File {
    /// The path as the rest of the app spells it: components joined by `/`.
    pub fn path(&self) -> String {
        self.components.join("/")
    }
}

/// One piece of the flattened torrent.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct V2Piece {
    /// Index into [`V2Info::files`].
    pub file_index: usize,
    /// Real bytes in this piece. Less than `piece_length` for a file's last
    /// piece; the remainder of the piece is alignment padding that is neither
    /// stored nor hashed.
    pub real_len: u32,
    /// The expected merkle root for this piece.
    pub hash: [u8; 32],
    /// How many leaves this piece's subtree has once padded. Normally
    /// `piece_length / BLOCK`, but a file small enough to fit in one piece
    /// pads only to `next_power_of_two(its block count)` - its piece hash IS the
    /// file's `pieces root`, and that root was computed over a smaller tree.
    pub pad_blocks: usize,
}

/// The flattened piece list for a whole v2 torrent.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct V2Layout {
    pub pieces: Vec<V2Piece>,
}

/// A parsed v2 (or hybrid) torrent: its info dict, and the piece list the
/// piece layers flatten it into.
#[derive(Debug, Clone)]
pub struct V2Meta {
    pub info: V2Info,
    pub layout: V2Layout,
}

// ---------------------------------------------------------------- merkle ---

/// The padding hash for a subtree `levels` deep, i.e. the value an all-padding
/// node takes. Leaves pad with `[0u8; 32]`; every level above is the pair hash
/// of two of the level below.
fn zero_hash(levels: u32) -> [u8; 32] {
    let mut h = [0u8; 32];
    for _ in 0..levels {
        h = hash_pair(&h, &h);
    }
    h
}

/// The merkle root of one piece's worth of data, computed in one go.
///
/// `data` is the piece's REAL bytes (a file's last piece is short). `pad_blocks`
/// is the leaf count of the subtree, from [`V2Piece::pad_blocks`].
///
/// Test-only on purpose. The engine verifies through [`V2PieceHasher`], which
/// streams and so never holds a whole piece; this is the obvious-by-inspection
/// version the tests check that one against. Two implementations of the same
/// rule is the point - a mistake in the streaming one shows up as a mismatch
/// instead of agreeing with itself.
#[cfg(test)]
fn piece_merkle_root(data: &[u8], pad_blocks: usize) -> [u8; 32] {
    let mut leaves: Vec<[u8; 32]> = data.chunks(BLOCK).map(sha256).collect();
    // A wholly-padding piece cannot occur (pieces are only created for real
    // data), but an empty slice would otherwise index out of bounds below.
    if leaves.is_empty() {
        leaves.push(sha256(&[]));
    }
    leaves.resize(pad_blocks.max(leaves.len()).next_power_of_two(), [0u8; 32]);
    merkle_root(&leaves)
}

/// Re-derive a file's `pieces root` from its piece hashes and check it.
///
/// This is the integrity check that makes `piece layers` trustworthy: the
/// layer arrives outside the info dict, so it is NOT covered by the info hash
/// and a hostile peer or tracker could otherwise hand over piece hashes for
/// data of its choosing. Checking it against `pieces root` - which IS inside
/// the info dict - is what closes that.
fn piece_layer_matches_root(
    piece_hashes: &[[u8; 32]],
    num_blocks: usize,
    blocks_per_piece: usize,
    pieces_root: &[u8; 32],
) -> bool {
    let total_leaves = num_blocks.next_power_of_two();
    let nodes = (total_leaves / blocks_per_piece).max(1);
    if piece_hashes.len() > nodes {
        return false;
    }
    let mut layer = piece_hashes.to_vec();
    layer.resize(nodes, zero_hash(blocks_per_piece.ilog2()));
    merkle_root(&layer) == *pieces_root
}

// ---------------------------------------------------- BEP 52 hash exchange ---

/// The most pieces a v2 torrent may have: libtorrent's default `max_pieces`.
const MAX_PIECES: u64 = 0x20_0000;

/// The BEP's own ceiling on one request: "Length SHOULD NOT be greater than
/// 512." A file with more piece-layer nodes than this needs several requests.
const MAX_HASHES_PER_REQUEST: usize = 512;

/// Plan the `hash request`s (engine patch 0008) that fetch a file's whole
/// piece layer. Only needed for a **magnet**: a `.torrent` already carries
/// `piece layers`.
///
/// Empty when the file needs no layer at all - either it has no data, or it
/// fits in one piece and its `pieces root` is already the piece hash.
pub fn plan_piece_layer_requests(
    pieces_root: [u8; 32],
    file_length: u64,
    piece_length: u32,
) -> Vec<librqbit_peer_protocol::HashRequest> {
    let blocks_per_piece = piece_length as usize / BLOCK;
    let num_blocks = (file_length as usize).div_ceil(BLOCK);
    if num_blocks <= blocks_per_piece {
        return Vec::new();
    }

    // All powers of two: `piece_length` is checked to be one, at least BLOCK.
    let total_leaves = num_blocks.next_power_of_two();
    let base_layer = blocks_per_piece.ilog2();
    let nodes = total_leaves / blocks_per_piece;
    let root_level = total_leaves.ilog2();

    // Runs are a power of two and index must be a multiple of the run
    // length, which `per_request` being a power-of-two divisor of `nodes`
    // guarantees.
    let per_request = nodes.min(MAX_HASHES_PER_REQUEST);
    (0..nodes)
        .step_by(per_request)
        .map(|index| librqbit_peer_protocol::HashRequest {
            pieces_root,
            base_layer,
            index: index as u32,
            length: per_request as u32,
            // Enough uncles to reach the root from the run's own root, in
            // the counting described at `V2Hashes::hashes_for`: the run's
            // subtree layers count too, and are not sent. A run spanning the
            // whole tree gets `log2(run) - 1`, and no uncles - exactly what
            // libtorrent asks for itself.
            proof_layers: root_level - base_layer - 1,
        })
        .collect()
}

/// Check a peer's `hashes` answer against the file's `pieces root`.
///
/// `base` is the run of hashes from the requested layer; `proof` is the uncle
/// hashes that follow, ordered from just above the base upwards - "ends with
/// the uncle hash closest to the root", as BEP 52 puts it.
///
/// This is the only thing standing between a peer and piece hashes of its
/// choosing: `pieces root` is inside the info dict and therefore covered by
/// the info hash, while everything the peer just sent is not.
pub fn verify_hashes(
    base: &[[u8; 32]],
    proof: &[[u8; 32]],
    index: u32,
    pieces_root: &[u8; 32],
) -> bool {
    if base.is_empty() || !base.len().is_power_of_two() {
        return false;
    }
    if !(index as usize).is_multiple_of(base.len()) {
        return false;
    }
    let mut node = merkle_root(base);
    let mut pos = index as usize / base.len();
    for sibling in proof {
        node = if pos.is_multiple_of(2) {
            hash_pair(&node, sibling)
        } else {
            hash_pair(sibling, &node)
        };
        pos /= 2;
    }
    node == *pieces_root
}

/// The most hashes one `hash request` from a peer gets: libtorrent's own
/// limit. Not [`MAX_HASHES_PER_REQUEST`], which is what we ask for.
const MAX_HASHES_SERVED: usize = 8192;

/// Answering `hash request` - the mirror of [`verify_hashes`].
///
/// # What can be answered, and from what
///
/// A `.torrent` carries `piece layers`: one hash per piece, per file. That is
/// the layer a peer resolving a v2 **magnet** asks for, and requests at it or
/// ABOVE it are answered from the tree built on it once, when the torrent is
/// added: a request costs what it returns, not a pass over the whole file, so
/// a peer cannot burn our CPU by repeating one.
///
/// Requests BELOW it - down to the 16 KiB leaf layer, which a peer asks for
/// to find the bad block in a piece that failed - are not in the file at all.
/// They are worked out from the piece's own bytes, which the engine reads off
/// the disk when we have the piece ([`librqbit::HashProvider::piece_for`],
/// engine patch 0034), one piece per request and one request per peer at a
/// time. Those bytes are checked against the piece hash first, so data that
/// went bad on the disk is refused rather than vouched for.
///
/// Rejecting is a legitimate answer under the BEP, and the caller turns
/// `None` into a `hash reject` rather than silence.
#[derive(Debug)]
pub struct V2Hashes {
    /// Per file, keyed by its `pieces root` - which is what the request names.
    files: std::collections::HashMap<[u8; 32], FileLayer>,
    piece_length: u32,
}

/// One file's merkle tree from its piece layer up, and where its pieces are.
#[derive(Debug, Clone)]
struct FileLayer {
    /// `tree[0]` is the piece layer, padded to a power of two with the
    /// padding hash for a subtree that deep - the same padding the root was
    /// computed over. Each next entry is the layer above; the last is the root
    /// alone. About twice the piece layer in memory. A file that fits in one
    /// piece has the root alone: its piece hash is its `pieces root`.
    tree: Vec<Vec<[u8; 32]>>,
    /// Which layer `tree[0]` sits at: `log2(piece_length / 16 KiB)`, or for a
    /// one-piece file `log2` of its block count rounded up to a power of two.
    piece_layer: u32,
    /// The engine's index of the file's first piece, and how many it has.
    first_piece: u32,
    pieces: u32,
    length: u64,
}

impl FileLayer {
    /// Which of this file's pieces holds the whole of a run below the piece
    /// layer. `None` for anything else - a run reaching above one piece, past
    /// the file's data, or not shaped as the BEP says.
    fn piece_of(&self, request: &librqbit_peer_protocol::HashRequest) -> Option<u32> {
        let length = request.length as usize;
        let index = request.index as usize;
        if request.base_layer >= self.piece_layer
            || !length.is_power_of_two()
            || !index.is_multiple_of(length)
            || request.base_layer + length.ilog2() > self.piece_layer
        {
            return None;
        }
        let piece = index >> (self.piece_layer - request.base_layer);
        (piece < self.pieces as usize).then_some(piece as u32)
    }
}

impl V2Hashes {
    /// Build from a parsed torrent. Files with no `pieces root` (empty ones)
    /// are skipped: there is nothing to hash.
    pub fn new(meta: &V2Meta) -> Self {
        let blocks_per_piece = meta.info.piece_length as usize / BLOCK;
        let mut files = std::collections::HashMap::new();
        for (index, file) in meta.info.files.iter().enumerate() {
            let Some(root) = file.pieces_root else { continue };
            let Some(first_piece) = meta.layout.pieces.iter().position(|p| p.file_index == index) else {
                continue;
            };
            let hashes: Vec<[u8; 32]> = meta
                .layout
                .pieces
                .iter()
                .filter(|p| p.file_index == index)
                .map(|p| p.hash)
                .collect();
            let pieces = hashes.len() as u32;
            let num_blocks = (file.length as usize).div_ceil(BLOCK);
            let (tree, piece_layer) = if num_blocks <= blocks_per_piece {
                (vec![vec![root]], num_blocks.next_power_of_two().ilog2())
            } else {
                let nodes = num_blocks.next_power_of_two() / blocks_per_piece;
                let mut padded = hashes;
                padded.resize(nodes, zero_hash(blocks_per_piece.ilog2()));
                let mut tree = vec![padded];
                while let Some(top) = tree.last().filter(|top| top.len() > 1) {
                    let above = top.chunks(2).map(|p| hash_pair(&p[0], &p[1])).collect();
                    tree.push(above);
                }
                (tree, blocks_per_piece.ilog2())
            };
            files.insert(
                root,
                FileLayer {
                    tree,
                    piece_layer,
                    first_piece: first_piece as u32,
                    pieces,
                    length: file.length,
                },
            );
        }
        V2Hashes {
            files,
            piece_length: meta.info.piece_length,
        }
    }

    /// True when there is nothing to serve, so nothing should be advertised.
    pub fn is_empty(&self) -> bool {
        self.files.is_empty()
    }
}

impl librqbit::HashProvider for V2Hashes {
    /// The hashes for one request against one file's layer. Whatever this
    /// produces has to walk back up to `pieces_root` under [`verify_hashes`].
    fn hashes_for(
        &self,
        request: &librqbit_peer_protocol::HashRequest,
    ) -> Option<Vec<[u8; 32]>> {
        let layer = self.files.get(&request.pieces_root)?;
        // Below the piece layer only the data has the answer: `piece_for`.
        if request.base_layer < layer.piece_layer {
            return None;
        }
        let length = request.length as usize;
        let index = request.index as usize;
        // One hash is allowed: BEP 52 asks for at least two, but libtorrent
        // 2.1 sends single-hash requests and spill answers them too.
        // At most what libtorrent itself will answer (`validate_hash_request`):
        // 256 KiB out, whatever the file. Asking for more is not a mistake
        // anybody makes; it is a small request for a large reply.
        if !length.is_power_of_two() || !index.is_multiple_of(length) || length > MAX_HASHES_SERVED {
            return None;
        }

        let up = (request.base_layer - layer.piece_layer) as usize;
        let level = layer.tree.get(up)?;
        let base = level.get(index..index.checked_add(length)?)?;
        let mut out = base.to_vec();

        // The proof: at each step up, the sibling of the node we are standing
        // on, starting from the run's own root. `proof_layers` counts from the
        // base layer, and the layers inside the run's subtree are left out
        // because the run itself implies them - libtorrent's rule
        // (`merkle_tree::get_hashes`, and `hash_picker::add_hashes` refuses an
        // answer with any other count), and spill's. A single hash implies
        // nothing, so it gets `proof_layers + 1`, its own sibling first.
        // `proof_layers` is the peer's u32: `+ 1` saturates rather than wraps.
        let uncles = request.proof_layers.saturating_add(1).saturating_sub(length.ilog2());
        let mut pos = index / length;
        for above in layer.tree.iter().skip(up + length.ilog2() as usize).take(uncles as usize) {
            if above.len() < 2 {
                // Asked for more ancestors than this tree has. Rejecting beats
                // padding the answer out with hashes that mean nothing.
                return None;
            }
            out.push(above[pos ^ 1]);
            pos /= 2;
        }
        // Fewer layers left than uncles asked for: the same refusal.
        (out.len() == length + uncles as usize).then_some(out)
    }

    fn piece_for(&self, request: &librqbit_peer_protocol::HashRequest) -> Option<u32> {
        let layer = self.files.get(&request.pieces_root)?;
        Some(layer.first_piece + layer.piece_of(request)?)
    }

    /// The same answer as [`Self::hashes_for`] gives above the piece layer,
    /// from the piece's bytes below it: its blocks hashed into the piece's own
    /// subtree, which must come out at the piece hash before any of it is
    /// sent, then the uncles inside that subtree and on up the file's tree.
    fn hashes_from_piece(
        &self,
        request: &librqbit_peer_protocol::HashRequest,
        piece: &[u8],
    ) -> Option<Vec<[u8; 32]>> {
        let layer = self.files.get(&request.pieces_root)?;
        let k = layer.piece_of(request)? as usize;
        let top = layer.piece_layer as usize;
        let base = request.base_layer as usize;
        let length = request.length as usize;

        // A file's last piece is short; the rest of what the engine read is
        // alignment padding, neither stored nor hashed - see the module docs.
        let piece_length = self.piece_length as u64;
        let real = (layer.length - k as u64 * piece_length).min(piece_length) as usize;
        let mut levels = vec![piece.get(..real)?.chunks(BLOCK).map(sha256).collect::<Vec<_>>()];
        levels[0].resize(1 << top, [0u8; 32]);
        while levels[levels.len() - 1].len() > 1 {
            let above = levels[levels.len() - 1].chunks(2).map(|p| hash_pair(&p[0], &p[1])).collect();
            levels.push(above);
        }
        if levels[top][0] != *layer.tree[0].get(k)? {
            tracing::warn!("v2: piece {} on disk no longer matches its hash", layer.first_piece as usize + k);
            return None;
        }

        let local = request.index as usize - (k << (top - base));
        let mut out = levels[base].get(local..local + length)?.to_vec();
        let mut uncles = request.proof_layers.saturating_add(1).saturating_sub(length.ilog2()) as usize;
        let mut pos = local / length;
        for level in &levels[base + length.ilog2() as usize..top] {
            if uncles == 0 {
                break;
            }
            out.push(level[pos ^ 1]);
            pos /= 2;
            uncles -= 1;
        }
        let mut pos = k;
        for above in &layer.tree {
            if uncles == 0 {
                break;
            }
            if above.len() < 2 {
                return None;
            }
            out.push(above[pos ^ 1]);
            pos /= 2;
            uncles -= 1;
        }
        (uncles == 0).then_some(out)
    }
}

// ----------------------------------------------------------------- parse ---

/// Parse a v2 or hybrid `.torrent`.
///
/// Returns `Ok(None)` for a plain v1 torrent - not an error, just nothing for
/// this module to do. Errors are strings because every caller is showing them
/// to a person who just picked a file.
pub fn parse(torrent_bytes: &[u8]) -> Result<Option<V2Meta>, String> {
    let info_bytes = match bencode::dict_get(torrent_bytes, b"info") {
        Some(b) => b,
        None => return Err("torrent has no info dictionary".into()),
    };

    // `piece layers` sits at the TOP level, outside the info dict, keyed by
    // each file's `pieces root`. A magnet has none of it, which is why the
    // info dict is parsed separately below.
    let mut layers: HashMap<[u8; 32], Vec<[u8; 32]>> = HashMap::new();
    if let Some(raw) = bencode::dict_get(torrent_bytes, b"piece layers") {
        for (k, v) in bencode::entries(raw) {
            if let (Ok(root), Some(bytes)) = (<[u8; 32]>::try_from(k), bencode::string(v)) {
                if !bytes.len().is_multiple_of(32) {
                    return Err("a piece layers entry is not a whole number of hashes".into());
                }
                layers.insert(
                    root,
                    bytes.as_chunks::<32>().0.to_vec(),
                );
            }
        }
    }

    let Some(info) = parse_info_dict(info_bytes)? else {
        return Ok(None);
    };
    Ok(Some(info.into_meta(&layers)?))
}

/// The part of a v2 torrent that lives inside the info dict.
///
/// Split out from [`parse`] because a **magnet** only ever has this much: the
/// piece layers arrive separately, over the BEP 52 hash exchange, and the
/// layout cannot be built until they do.
#[derive(Debug, Clone)]
pub struct V2Info {
    pub name: String,
    pub piece_length: u32,
    pub files: Vec<V2File>,
    /// True when the same info dict also carries the v1 keys, i.e. a hybrid.
    /// Hybrids can be downloaded either way; v2-only cannot.
    pub has_v1: bool,
    pub private: bool,
    /// SHA-256 of the info dict - the v2 info hash.
    pub info_hash_v2: [u8; 32],
    /// The raw info dict, for BEP 9 metadata exchange.
    pub info_bytes: Vec<u8>,
}

impl V2Info {
    /// The one file, when this is a single-file torrent as BEP 52 has it -
    /// and libtorrent reads it: one file at the root of the file tree,
    /// written straight into the save folder under its own name, whatever
    /// `name` says (`name` is advisory in v2). A hybrid goes by its v1 half's
    /// form instead, as libtorrent does, so it never is one here.
    pub fn single_file(&self) -> Option<&V2File> {
        match self.files.as_slice() {
            [only] if !self.has_v1 && only.components.len() == 1 => Some(only),
            _ => None,
        }
    }

    /// The 20-byte info hash a v2-only torrent uses on the wire.
    ///
    /// BEP 52 truncates the SHA-256 info hash to 20 bytes for the BEP 3
    /// handshake, the DHT and tracker announces, precisely so that the v1
    /// transport keeps working unchanged. This is what makes a v2 swarm
    /// reachable without any new peer messages.
    pub fn truncated_info_hash(&self) -> [u8; 20] {
        *self.info_hash_v2.first_chunk().unwrap()
    }

    /// Combine with the piece layers, from wherever they came, into the full
    /// picture. Every layer is checked against its file's `pieces root` here.
    pub fn into_meta(self, layers: &HashMap<[u8; 32], Vec<[u8; 32]>>) -> Result<V2Meta, String> {
        let layout = build_layout(&self.files, self.piece_length, layers)?;
        Ok(V2Meta { info: self, layout })
    }
}

/// Parse a v2 info dictionary. `Ok(None)` for a v1-only dict.
pub fn parse_info_dict(info_bytes: &[u8]) -> Result<Option<V2Info>, String> {
    // Walked once whole up front, so a malformed or nesting-bomb dict is
    // refused here rather than half-read by the lookups below.
    bencode::skip(info_bytes, 0).ok_or("info dictionary is not valid bencode")?;
    let int = |key: &[u8]| bencode::dict_get(info_bytes, key).and_then(bencode::int);

    match int(b"meta version") {
        None => return Ok(None), // v1 only: not ours
        Some(2) => {}
        Some(v) => return Err(format!("unsupported meta version {v}; only v2 is defined")),
    }

    let piece_length: u32 = int(b"piece length")
        .and_then(|v| u32::try_from(v).ok())
        .ok_or("v2 torrent has no usable piece length")?;
    if piece_length < BLOCK as u32 || !piece_length.is_power_of_two() {
        return Err(format!(
            "invalid v2 piece length {piece_length}: must be a power of two and at least {BLOCK}"
        ));
    }

    let name = bencode::dict_get(info_bytes, b"name")
        .and_then(bencode::string)
        .map(|b| String::from_utf8_lossy(b).into_owned())
        .unwrap_or_else(|| String::from("(unnamed torrent)"));

    let tree = bencode::dict_get(info_bytes, b"file tree")
        .filter(|t| t.starts_with(b"d"))
        .ok_or("v2 torrent has no file tree")?;

    let mut files = Vec::new();
    let mut path = Vec::new();
    walk_file_tree(tree, &mut path, &mut files)?;
    if files.is_empty() {
        return Err("v2 file tree contains no files".into());
    }
    // A magnet's info dict arrives from a peer, and the piece-layer plan, the
    // hashes received and the hash tree all grow with the piece count: a file
    // "of" 2^62 bytes meant a plan of 2^39 requests - a hang, then an abort,
    // again on every restart. libtorrent refuses past the same count.
    let pieces = files
        .iter()
        .map(|f| f.length.div_ceil(piece_length as u64))
        .fold(0u64, u64::saturating_add);
    if pieces > MAX_PIECES {
        return Err(format!("v2 torrent has {pieces} pieces, more than the {MAX_PIECES} allowed"));
    }

    Ok(Some(V2Info {
        name,
        piece_length,
        files,
        has_v1: bencode::dict_get(info_bytes, b"pieces").is_some(),
        private: int(b"private") == Some(1),
        info_hash_v2: sha256(info_bytes),
        info_bytes: info_bytes.to_vec(),
    }))
}

/// Depth-first walk of the nested `file tree`, in bencode key order.
///
/// A leaf is a dict holding the empty-string key; everything else is a
/// directory. That empty key is what makes the format unambiguous, since a
/// directory and a file can otherwise look alike.
///
/// Recursion is bounded: `parse_info_dict` has already walked the whole dict
/// through `bencode::skip`, which refuses nesting past its depth guard.
fn walk_file_tree(
    dict: &[u8],
    path: &mut Vec<String>,
    out: &mut Vec<V2File>,
) -> Result<(), String> {
    for (key, value) in bencode::entries(dict) {
        if key.is_empty() {
            // Leaf: this node's own path is the file.
            let length = bencode::dict_get(value, b"length")
                .and_then(bencode::int)
                .and_then(|v| u64::try_from(v).ok())
                .ok_or_else(|| format!("v2 file {} has no length", path.join("/")))?;
            let pieces_root = match bencode::dict_get(value, b"pieces root").and_then(bencode::string) {
                Some(b) => Some(
                    <[u8; 32]>::try_from(b)
                        .map_err(|_| format!("v2 file {} has a malformed pieces root", path.join("/")))?,
                ),
                None if length == 0 => None,
                None => {
                    return Err(format!("v2 file {} has no pieces root", path.join("/")));
                }
            };
            out.push(V2File {
                components: path.clone(),
                length,
                pieces_root,
            });
            continue;
        }
        let component = String::from_utf8_lossy(key).into_owned();
        // A path component that escapes the torrent root would let a torrent
        // write anywhere on the disk. Refuse rather than sanitise: a torrent
        // containing one is not a torrent anyone should be downloading.
        if component == ".." || component == "." || component.contains('/') || component.contains('\\') {
            return Err(format!("v2 file tree has an illegal path component {component:?}"));
        }
        let entries = Some(value)
            .filter(|v| v.starts_with(b"d"))
            .ok_or_else(|| format!("v2 file tree entry {component:?} is not a dictionary"))?;
        path.push(component);
        walk_file_tree(entries, path, out)?;
        path.pop();
    }
    Ok(())
}

/// Flatten the files into the piece list, validating each `piece layers` entry
/// against the file's `pieces root` as it goes.
fn build_layout(
    files: &[V2File],
    piece_length: u32,
    layers: &HashMap<[u8; 32], Vec<[u8; 32]>>,
) -> Result<V2Layout, String> {
    let blocks_per_piece = piece_length as usize / BLOCK;
    let mut pieces = Vec::new();

    for (file_index, f) in files.iter().enumerate() {
        let Some(root) = f.pieces_root else {
            continue; // empty file: no data, no pieces
        };
        let num_blocks = (f.length as usize).div_ceil(BLOCK);
        let num_pieces = (f.length).div_ceil(piece_length as u64) as usize;

        let hashes: Vec<[u8; 32]> = if num_blocks <= blocks_per_piece {
            // Single-piece file: its one piece hash IS the pieces root, and
            // there is deliberately no piece layers entry.
            if layers.contains_key(&root) {
                return Err(format!(
                    "v2 file {} fits in one piece but still has a piece layers entry",
                    f.path()
                ));
            }
            vec![root]
        } else {
            let hashes = layers.get(&root).cloned().ok_or_else(|| {
                format!("v2 torrent has no piece layers entry for {}", f.path())
            })?;
            if hashes.len() != num_pieces {
                return Err(format!(
                    "v2 piece layers entry for {} has {} hashes, expected {}",
                    f.path(),
                    hashes.len(),
                    num_pieces
                ));
            }
            if !piece_layer_matches_root(&hashes, num_blocks, blocks_per_piece, &root) {
                return Err(format!(
                    "v2 piece layers for {} do not hash to its pieces root",
                    f.path()
                ));
            }
            hashes
        };

        let pad_blocks = if num_blocks <= blocks_per_piece {
            num_blocks.next_power_of_two()
        } else {
            blocks_per_piece
        };

        for (i, hash) in hashes.into_iter().enumerate() {
            let file_offset = i as u64 * piece_length as u64;
            let real_len = (f.length - file_offset).min(piece_length as u64) as u32;
            pieces.push(V2Piece {
                file_index,
                real_len,
                hash,
                pad_blocks,
            });
        }
    }

    Ok(V2Layout { pieces })
}

// -------------------------------------------------------------- verifier ---

/// Verifies v2 pieces for one torrent, through librqbit's piece-verification
/// seam (engine patch 0008).
///
/// Indexed by the engine's global piece index, which lines up with
/// [`V2Layout::pieces`] because [`synthetic_v1`] lays the files out in the same
/// order and pads each to a piece boundary.
impl librqbit::PieceVerifier for V2Layout {
    fn hasher(&self, piece_index: u32) -> Option<Box<dyn librqbit::PieceHasher>> {
        let piece = self.pieces.get(piece_index as usize)?;
        Some(Box::new(V2PieceHasher::new(piece)))
    }
}

/// Hashes one piece into its merkle root as the bytes arrive.
///
/// Streaming rather than buffering the piece: pieces can be 16 MB and the
/// initial check walks every one of them, so this keeps a single 16 KiB block
/// in hand and folds each finished block into a leaf.
struct V2PieceHasher {
    /// Real bytes still wanted. Anything past this is the alignment padding
    /// that follows a file's last piece, which is neither stored nor hashed -
    /// the engine feeds it to us because its flat layout has a padding file
    /// there, and dropping it here is what makes the two views agree.
    remaining: usize,
    leaves: BlockHasher<[u8; 32]>,
    expected: [u8; 32],
    pad_blocks: usize,
}

impl V2PieceHasher {
    fn new(piece: &V2Piece) -> Self {
        V2PieceHasher {
            remaining: piece.real_len as usize,
            leaves: BlockHasher::new(BLOCK, sha256),
            expected: piece.hash,
            pad_blocks: piece.pad_blocks,
        }
    }
}

impl librqbit::PieceHasher for V2PieceHasher {
    fn update(&mut self, buf: &[u8]) {
        let take = buf.len().min(self.remaining);
        self.remaining -= take;
        self.leaves.push(&buf[..take]);
    }

    fn verify(self: Box<Self>) -> bool {
        // A trailing partial block is hashed over its real bytes, never padded
        // out to 16 KiB - see the module docs.
        let mut leaves = self.leaves.finish();
        if leaves.is_empty() {
            return false;
        }
        let target = self.pad_blocks.max(leaves.len()).next_power_of_two();
        leaves.resize(target, [0u8; 32]);
        merkle_root(&leaves) == self.expected
    }
}

// ----------------------------------------------------------- v2 magnets ---

/// Drives a v2-only magnet from a bare info hash to a downloadable torrent.
///
/// A magnet gives us nothing but the truncated SHA-256 hash. The info dict
/// arrives over BEP 9, but `piece layers` is **not** part of it, so the piece
/// hashes have to be fetched from the peer with the BEP 52 hash messages
/// before anything can be verified. This object is the whole conversation:
///
/// 1. [`MetadataInterceptor::verify_info`] - the engine's own check is SHA-1,
///    which is the wrong function for a v2 torrent.
/// 2. [`MetadataInterceptor::hash_requests`] - what to ask the peer for.
/// 3. [`MetadataInterceptor::on_hashes`] - each answer, verified against the
///    file's `pieces root` before it is believed.
/// 4. [`MetadataInterceptor::substitute_info`] - the v1-shaped model the
///    engine drives, once everything has arrived.
///
/// It is then installed as the torrent's [`librqbit::PieceVerifier`] too, so
/// the layers it collected are what pieces are checked against. The same
/// object plays both parts precisely so they cannot disagree.
#[derive(Debug, Default)]
pub struct V2Magnet {
    inner: std::sync::Mutex<MagnetInner>,
}

#[derive(Debug, Default)]
struct MagnetInner {
    info: Option<V2Info>,
    /// `pieces root` -> the runs received so far, keyed by base-layer index.
    /// A BTreeMap so they reassemble in order however they arrive.
    received: HashMap<[u8; 32], std::collections::BTreeMap<u32, Vec<[u8; 32]>>>,
    /// `pieces root` -> how many runs were asked for.
    expected: HashMap<[u8; 32], usize>,
    /// Every request we sent. The engine hands over any `hashes` message a
    /// peer sends, asked for or not; only answers to these are kept, else a
    /// peer could add runs nobody planned - forged one-hash runs verify
    /// trivially - and the magnet would never count as complete.
    asked: Vec<librqbit_peer_protocol::HashRequest>,
    /// Complete, once every layer has arrived and verified.
    meta: Option<V2Meta>,
    /// The verified piece layers, by `pieces root`, for the stored `.torrent`.
    layers: HashMap<[u8; 32], Vec<[u8; 32]>>,
    /// What we serve once complete. Until then every request is rejected.
    hashes: Option<V2Hashes>,
}

impl V2Magnet {
    fn lock(&self) -> anyhow::Result<std::sync::MutexGuard<'_, MagnetInner>> {
        self.inner
            .lock()
            .map_err(|_| anyhow::anyhow!("v2 magnet state poisoned"))
    }
}

impl MagnetInner {
    fn complete(&self) -> bool {
        self.expected
            .iter()
            .all(|(root, n)| self.received.get(root).map(|m| m.len()) == Some(*n))
    }

    /// Assemble what arrived into the finished picture.
    fn finalise(&mut self) -> Result<(), String> {
        let info = self.info.clone().ok_or("bug: no info dict")?;
        let mut layers: HashMap<[u8; 32], Vec<[u8; 32]>> = HashMap::new();
        for file in &info.files {
            let Some(root) = file.pieces_root else { continue };
            let Some(runs) = self.received.get(&root) else { continue };
            let mut all: Vec<[u8; 32]> = runs.values().flatten().copied().collect();
            // Trim the tree padding: the last run is padded up to a power of
            // two, and nodes past the file's real piece count cover nothing.
            all.truncate(file.length.div_ceil(info.piece_length as u64) as usize);
            layers.insert(root, all);
        }
        let meta = info.into_meta(&layers)?;
        self.hashes = Some(V2Hashes::new(&meta));
        self.meta = Some(meta);
        self.layers = layers;
        Ok(())
    }
}

impl librqbit::MetadataInterceptor for V2Magnet {
    fn verify_info(&self, info_bytes: &[u8], info_hash: librqbit::Id20) -> bool {
        // BEP 52: a v2-only torrent is known by its SHA-256 info hash
        // truncated to 20 bytes.
        let ok = sha256(info_bytes)[..20] == info_hash.0[..];
        tracing::debug!(len = info_bytes.len(), ok, "v2 magnet: verify_info");
        ok
    }

    fn hash_requests(
        &self,
        info_bytes: &[u8],
    ) -> anyhow::Result<Vec<librqbit_peer_protocol::HashRequest>> {
        tracing::debug!(len = info_bytes.len(), "v2 magnet: hash_requests");
        let info = crate::bittorrent::v2::parse_info_dict(info_bytes)
            .map_err(|e| anyhow::anyhow!("{e}"))?
            .ok_or_else(|| anyhow::anyhow!("a v2 magnet resolved to a v1 info dictionary"))?;

        let mut out = Vec::new();
        let mut inner = self.lock()?;

        for f in &info.files {
            let Some(root) = f.pieces_root else { continue };
            let plans = plan_piece_layer_requests(root, f.length, info.piece_length);
            if plans.is_empty() {
                continue; // fits in one piece: its pieces root IS the hash
            }
            inner.expected.insert(root, plans.len());
            inner.asked.extend(plans.iter().copied());
            out.extend(plans);
        }
        tracing::debug!(files = info.files.len(), requests = out.len(), "v2 magnet: planned");
        inner.info = Some(info);
        Ok(out)
    }

    fn on_hashes(
        &self,
        request: &librqbit_peer_protocol::HashRequest,
        hashes: &[[u8; 32]],
    ) -> anyhow::Result<bool> {
        let mut inner = self.lock()?;
        if !inner.asked.contains(request) {
            tracing::debug!(?request, "v2 magnet: ignoring hashes nobody asked for");
            return Ok(false);
        }
        // The run, then exactly the uncles from its own root up to the
        // file's root: a run from a lower layer with a longer proof would
        // verify too, and then fail to assemble.
        let want = request.length as usize;
        let uncles = (request.proof_layers + 1).saturating_sub(request.length.ilog2()) as usize;
        if hashes.len() != want + uncles {
            anyhow::bail!(
                "peer sent {} hashes for a request of {want} plus {uncles} proof hashes",
                hashes.len()
            );
        }
        let (base, proof) = hashes.split_at(want);

        // Verified BEFORE it is stored. `pieces root` is inside the info dict
        // and covered by the info hash; nothing the peer just sent is.
        if !verify_hashes(base, proof, request.index, &request.pieces_root) {
            anyhow::bail!("peer sent hashes that do not match the file's pieces root");
        }

        inner
            .received
            .entry(request.pieces_root)
            .or_default()
            .insert(request.index, base.to_vec());

        if !inner.complete() {
            return Ok(false);
        }
        inner.finalise().map_err(|e| anyhow::anyhow!("{e}"))?;
        Ok(true)
    }

    fn substitute_info(&self, info_bytes: &[u8]) -> anyhow::Result<Vec<u8>> {
        tracing::debug!("v2 magnet: substitute_info");
        let mut inner = self.lock()?;
        if inner.meta.is_none() {
            // No file needed a piece layer - every one of them fits in a
            // single piece, so its pieces root is already its piece hash.
            if inner.info.is_none() {
                inner.info = crate::bittorrent::v2::parse_info_dict(info_bytes)
                    .map_err(|e| anyhow::anyhow!("{e}"))?;
            }
            inner.finalise().map_err(|e| anyhow::anyhow!("{e}"))?;
        }
        let meta = inner.meta.as_ref().expect("finalise sets it or errors");
        // The info dict, NOT a whole torrent - see synthetic_v1.
        Ok(synthetic_v1_info_ben(meta).to_bytes())
    }

    /// The fetched layers go into the stored `.torrent`, as `piece layers`,
    /// so after a restart [`apply`] finds a complete v2 torrent instead of an
    /// info dict it cannot verify a piece with.
    fn torrent_bytes(&self, plain: bytes::Bytes) -> anyhow::Result<bytes::Bytes> {
        let inner = self.lock()?;
        Ok(with_piece_layers(&plain, &inner.layers).into())
    }
}

/// A magnet's layers are served the moment they are verified: anyone else
/// resolving the same magnet can get them from us. Rejected until then.
impl librqbit::HashProvider for V2Magnet {
    fn hashes_for(
        &self,
        request: &librqbit_peer_protocol::HashRequest,
    ) -> Option<Vec<[u8; 32]>> {
        self.inner.lock().ok()?.hashes.as_ref()?.hashes_for(request)
    }

    fn piece_for(&self, request: &librqbit_peer_protocol::HashRequest) -> Option<u32> {
        self.inner.lock().ok()?.hashes.as_ref()?.piece_for(request)
    }

    fn hashes_from_piece(
        &self,
        request: &librqbit_peer_protocol::HashRequest,
        piece: &[u8],
    ) -> Option<Vec<[u8; 32]>> {
        self.inner.lock().ok()?.hashes.as_ref()?.hashes_from_piece(request, piece)
    }
}

/// `torrent` (a bencoded dict whose keys all sort before `piece layers`, as
/// the engine's `announce`/`announce-list`/`info` do) with a `piece layers`
/// entry added. Unchanged when there are no layers: a torrent whose files all
/// fit in one piece has none.
fn with_piece_layers(torrent: &[u8], layers: &HashMap<[u8; 32], Vec<[u8; 32]>>) -> Vec<u8> {
    if layers.is_empty() {
        return torrent.to_vec();
    }
    let layers = Ben::Dict(
        layers
            .iter()
            .map(|(root, hashes)| (root.to_vec(), Ben::Bytes(hashes.as_flattened().to_vec())))
            .collect(),
    )
    .to_bytes();
    // Every other entry copied byte for byte - the info dict above all, whose
    // bytes are the info hash - and the new one at its sorted place.
    let mut entries: Vec<(&[u8], &[u8])> = bencode::entries(torrent).collect();
    let end = entries.last().map_or(1, |(_, v)| v.as_ptr() as usize - torrent.as_ptr() as usize + v.len());
    if end + 1 != torrent.len() {
        return torrent.to_vec(); // not a dict we read to the end: left alone
    }
    entries.retain(|(k, _)| *k != b"piece layers");
    entries.push((b"piece layers", &layers));
    entries.sort_by(|a, b| a.0.cmp(b.0));
    let mut out = b"d".to_vec();
    for (k, v) in entries {
        out.extend_from_slice(format!("{}:", k.len()).as_bytes());
        out.extend_from_slice(k);
        out.extend_from_slice(v);
    }
    out.push(b'e');
    out
}

impl librqbit::PieceVerifier for V2Magnet {
    fn hasher(&self, piece_index: u32) -> Option<Box<dyn librqbit::PieceHasher>> {
        let inner = self.inner.lock().ok()?;
        let piece = inner
            .meta
            .as_ref()?
            .layout
            .pieces
            .get(piece_index as usize)?;
        Some(Box::new(V2PieceHasher::new(piece)))
    }
}

// --------------------------------------------------------------- hybrids ---

/// A hybrid torrent's v2 half, beside the v1 half the engine drives.
///
/// Three jobs, all of them the v2 side of a torrent the engine models as v1:
///
/// - **Serving** hashes, as [`V2Hashes`] does for a v2-only torrent, so a
///   v2-only peer can start the torrent from us.
/// - **Fetching** the `piece layers` when the torrent arrived without them -
///   every hybrid magnet, whose info dict never holds them. They are asked of
///   live peers that speak v2 ([`librqbit::HashProvider::wanted`], engine
///   patch 0034) and believed only once they hash to each file's `pieces
///   root`. Not over the metadata exchange the way [`V2Magnet`] fetches them:
///   there a peer that cannot answer would hold the magnet up, and most of a
///   hybrid's swarm is v1 clients. Once in, the session finishes the job
///   ([`take_layered`]): the pieces it already had are checked against v2,
///   and the layers go into the stored `.torrent`, so no restart, recheck or
///   move fetches them again.
/// - **Checking** every piece against both halves once the layers are in. A
///   hybrid whose v1 and v2 hashes describe different data would hand v2
///   peers data that fails their check; a piece that passes one half and not
///   the other marks the torrent ([`take_inconsistent`]) for the session to
///   pause with an error, as libtorrent does.
#[derive(Debug)]
pub struct Hybrid {
    /// The v1 info hash, which is what the engine knows the torrent by.
    id: String,
    /// The v1 piece hashes, from the info dict's `pieces`.
    v1: Vec<[u8; 20]>,
    /// The v2 layers: complete from a `.torrent` that has them, otherwise
    /// filled in by [`MetadataInterceptor::on_hashes`] as peers answer.
    v2: V2Magnet,
    /// What fetching the layers takes, and when each was last handed out.
    plans: Vec<librqbit_peer_protocol::HashRequest>,
    asked: std::sync::Mutex<HashMap<([u8; 32], u32), std::time::Instant>>,
}

/// How long a request handed to one peer waits before the next gets it too.
const ASK_AGAIN: std::time::Duration = std::time::Duration::from_secs(20);

impl Hybrid {
    /// `meta` when the `.torrent` carried its layers, `None` to fetch them.
    fn new(info: V2Info, v1: Vec<[u8; 20]>, meta: Option<V2Meta>) -> Self {
        use librqbit::MetadataInterceptor;
        let id = librqbit::Id20::new(sha1(&info.info_bytes)).as_string();
        let v2 = V2Magnet::default();
        let plans = match meta {
            Some(meta) => {
                if let Ok(mut inner) = v2.lock() {
                    inner.hashes = Some(V2Hashes::new(&meta));
                    inner.info = Some(meta.info.clone());
                    inner.meta = Some(meta);
                }
                Vec::new()
            }
            None => v2.hash_requests(&info.info_bytes).unwrap_or_default(),
        };
        Hybrid {
            id,
            v1,
            v2,
            plans,
            asked: Default::default(),
        }
    }

    /// Which torrent this is: its address, which is what
    /// [`owner_of`] finds through the engine's handle.
    fn owner(&self) -> usize {
        self as *const Self as usize
    }

    /// The layers are in: pieces are checked against both halves.
    pub fn has_layers(&self) -> bool {
        self.v2.lock().is_ok_and(|inner| inner.meta.is_some())
    }
}

impl librqbit::HashProvider for Hybrid {
    fn hashes_for(&self, request: &librqbit_peer_protocol::HashRequest) -> Option<Vec<[u8; 32]>> {
        self.v2.hashes_for(request)
    }

    fn piece_for(&self, request: &librqbit_peer_protocol::HashRequest) -> Option<u32> {
        self.v2.piece_for(request)
    }

    fn hashes_from_piece(
        &self,
        request: &librqbit_peer_protocol::HashRequest,
        piece: &[u8],
    ) -> Option<Vec<[u8; 32]>> {
        self.v2.hashes_from_piece(request, piece)
    }

    /// The layer requests still unanswered, each to one peer at a time.
    fn wanted(&self) -> Vec<librqbit_peer_protocol::HashRequest> {
        let Ok(inner) = self.v2.lock() else { return Vec::new() };
        if inner.meta.is_some() {
            return Vec::new();
        }
        let Ok(mut asked) = self.asked.lock() else { return Vec::new() };
        let now = std::time::Instant::now();
        self.plans
            .iter()
            .filter(|r| !inner.received.get(&r.pieces_root).is_some_and(|got| got.contains_key(&r.index)))
            .filter(|r| {
                let key = (r.pieces_root, r.index);
                let due = asked.get(&key).is_none_or(|at| now.duration_since(*at) >= ASK_AGAIN);
                if due {
                    asked.insert(key, now);
                }
                due
            })
            .copied()
            .collect()
    }

    fn on_hashes(&self, request: &librqbit_peer_protocol::HashRequest, hashes: &[[u8; 32]]) {
        use librqbit::MetadataInterceptor;
        // Only answers to what we asked: an answer at another layer would
        // still prove against the root, and then be assembled as the wrong one.
        if !self.plans.contains(request) || self.has_layers() {
            return;
        }
        match MetadataInterceptor::on_hashes(&self.v2, request, hashes) {
            Ok(true) => {
                tracing::info!("hybrid {}: piece layers fetched; checking v1 and v2 from now on", self.id);
                if let Ok(inner) = self.v2.lock()
                    && let Some(meta) = inner.meta.clone()
                    && let Ok(mut all) = LAYERED.lock()
                {
                    all.push(Layered {
                        id: self.id.clone(),
                        owner: self.owner(),
                        v1: self.v1.clone(),
                        meta,
                        layers: inner.layers.clone(),
                    });
                }
            }
            Ok(false) => {}
            Err(e) => tracing::debug!("hybrid {}: a peer's hashes were refused: {e:#}", self.id),
        }
    }
}

impl librqbit::PieceVerifier for Hybrid {
    /// Both halves, once the layers are in. Until then `None`, and the engine
    /// checks the v1 hash itself.
    fn hasher(&self, piece_index: u32) -> Option<Box<dyn librqbit::PieceHasher>> {
        let inner = self.v2.lock().ok()?;
        let piece = inner.meta.as_ref()?.layout.pieces.get(piece_index as usize)?;
        Some(Box::new(HybridHasher {
            v1: <Sha1 as ISha1>::new(),
            v1_expected: *self.v1.get(piece_index as usize)?,
            v2: V2PieceHasher::new(piece),
            id: self.id.clone(),
            owner: self.owner(),
            piece: piece_index,
        }))
    }
}

/// One hybrid piece through both halves: SHA-1 over everything the engine
/// reads (the v1 piece, padding included), the merkle root over the real bytes.
struct HybridHasher {
    v1: Sha1,
    v1_expected: [u8; 20],
    v2: V2PieceHasher,
    id: String,
    owner: usize,
    piece: u32,
}

impl librqbit::PieceHasher for HybridHasher {
    fn update(&mut self, buf: &[u8]) {
        self.v1.update(buf);
        librqbit::PieceHasher::update(&mut self.v2, buf);
    }

    fn verify(self: Box<Self>) -> bool {
        let HybridHasher { v1, v1_expected, v2, id, owner, piece } = *self;
        let v1_ok = v1.finish() == v1_expected;
        let v2_ok = librqbit::PieceHasher::verify(Box::new(v2));
        if v1_ok != v2_ok {
            tracing::warn!(
                "hybrid {id}: piece {piece} passes its v{} hash and fails its v{} one - the torrent's two halves describe different data",
                if v1_ok { 1 } else { 2 },
                if v1_ok { 2 } else { 1 },
            );
            mark_inconsistent(Inconsistent { id, owner });
        }
        v1_ok && v2_ok
    }
}

/// The [`Hybrid`] a torrent's handle has, as [`Hybrid::owner`] gives it -
/// which torrent in which session, where the info hash would only say which
/// torrent. `None` for one without a hash provider.
fn owner_of(handle: &librqbit::ManagedTorrent) -> Option<usize> {
    handle.hash_provider().map(|p| std::sync::Arc::as_ptr(p) as *const () as usize)
}

/// A hybrid caught with halves that disagree, until the session that has it
/// takes it ([`take_inconsistent`]).
pub struct Inconsistent {
    /// The v1 info hash.
    pub id: String,
    owner: usize,
}

impl Inconsistent {
    pub fn is_of(&self, handle: &librqbit::ManagedTorrent) -> bool {
        owner_of(handle) == Some(self.owner)
    }
}

static INCONSISTENT: std::sync::Mutex<Vec<Inconsistent>> = std::sync::Mutex::new(Vec::new());

/// Once per torrent: each later piece that disagrees would say it again.
pub(crate) fn mark_inconsistent(bad: Inconsistent) {
    if let Ok(mut all) = INCONSISTENT.lock()
        && !all.iter().any(|b| b.owner == bad.owner)
    {
        all.push(bad);
    }
}

/// The hybrids whose two halves disagreed since the last call, out of those
/// `ours` says belong to the caller.
pub fn take_inconsistent(ours: impl Fn(&Inconsistent) -> bool) -> Vec<Inconsistent> {
    take_ours(&INCONSISTENT, ours)
}

/// What `ours` claims of `list`, the rest left for the others: several
/// sessions run at once in tests, and one must not take another's.
fn take_ours<T>(list: &std::sync::Mutex<Vec<T>>, ours: impl Fn(&T) -> bool) -> Vec<T> {
    let Ok(mut all) = list.lock() else { return Vec::new() };
    let (mine, rest): (Vec<T>, Vec<T>) = all.drain(..).partition(|t| ours(t));
    *all = rest;
    mine
}

/// A hybrid whose `piece layers` just came in from peers, until the session
/// that has it takes it ([`take_layered`]) and [`finish_layered`]s it.
pub struct Layered {
    /// The v1 info hash.
    pub id: String,
    owner: usize,
    v1: Vec<[u8; 20]>,
    meta: V2Meta,
    layers: HashMap<[u8; 32], Vec<[u8; 32]>>,
}

static LAYERED: std::sync::Mutex<Vec<Layered>> = std::sync::Mutex::new(Vec::new());

pub fn take_layered(ours: impl Fn(&Layered) -> bool) -> Vec<Layered> {
    take_ours(&LAYERED, ours)
}

impl Layered {
    pub fn is_of(&self, handle: &librqbit::ManagedTorrent) -> bool {
        owner_of(handle) == Some(self.owner)
    }

    /// Whether a whole piece, as the engine reads it (padding as zeros),
    /// passes its v1 hash and its v2 one.
    fn passes(&self, index: u32, piece: &[u8]) -> (bool, bool) {
        let v1 = self.v1.get(index as usize).is_some_and(|h| sha1(piece) == *h);
        let v2 = self.meta.layout.pieces.get(index as usize).is_some_and(|p| {
            let mut hasher = V2PieceHasher::new(p);
            librqbit::PieceHasher::update(&mut hasher, piece);
            librqbit::PieceHasher::verify(Box::new(hasher))
        });
        (v1, v2)
    }
}

/// The rest of a hybrid's layers arriving. The pieces it had by then were
/// checked against v1 only, so each is read back and checked against v2 as
/// well - once per torrent, since the layers are then kept in its stored
/// `.torrent` (on the handle for re-adds, in persistence for restarts) and
/// every later piece is checked against both as it comes. Only then: a quit
/// halfway through leaves the layers to be fetched, and the check run, again.
///
/// Halves that disagree are marked for the session to pause, as a piece
/// caught live would be. A piece that fails both went bad on the disk, which
/// is a recheck's business, not this one's. Put back for the next call if the
/// torrent is not running or a read fails.
pub async fn finish_layered(rq: &librqbit::Session, handle: &std::sync::Arc<librqbit::ManagedTorrent>, done: Layered) {
    let requeue = |done: Layered| {
        if let Ok(mut all) = LAYERED.lock() {
            all.push(done);
        }
    };
    let Some(live) = handle.live() else { return requeue(done) };
    let had: Vec<u32> = handle
        .with_chunk_tracker(|c| c.get_have_pieces().as_slice().iter_ones().map(|i| i as u32).collect())
        .unwrap_or_default();
    for index in had {
        match live.read_had_piece(index).await {
            Ok(Some(piece)) => {
                if let (true, false) = done.passes(index, &piece) {
                    tracing::warn!(
                        "hybrid {}: piece {index}, had before the layers came, passes its v1 hash and fails its v2 one",
                        done.id
                    );
                    return mark_inconsistent(Inconsistent { id: done.id, owner: done.owner });
                }
            }
            Ok(None) => {}
            Err(e) => {
                tracing::debug!("hybrid {}: reading piece {index} back: {e:#}", done.id);
                return requeue(done);
            }
        }
    }
    let Some(meta) = handle.metadata.load_full() else { return requeue(done) };
    let bytes = with_piece_layers(&meta.torrent_bytes, &done.layers);
    match rq.replace_torrent_bytes(handle, bytes.into()).await {
        Ok(()) => tracing::info!("hybrid {}: piece layers kept", done.id),
        Err(e) => tracing::warn!("hybrid {}: keeping its piece layers: {e:#}", done.id),
    }
}

/// A hybrid's v1 piece hashes, once its two halves are shown to describe the
/// same files laid out the same way: the v1 `files` (or single `length`)
/// minus BEP 47 padding are the v2 file tree's files with data, in the same
/// order, with the same paths and lengths, and every one starts on a piece
/// boundary - which is what makes v1 piece N the v2 layout's piece N. A hybrid
/// that fails this is refused, as libtorrent refuses it.
fn hybrid_v1_pieces(info: &V2Info) -> Result<Vec<[u8; 20]>, String> {
    let differ = |why: String| Err(format!("this hybrid torrent's v1 and v2 halves describe different files: {why}"));
    let dict = info.info_bytes.as_slice();
    let pieces = bencode::dict_get(dict, b"pieces")
        .and_then(bencode::string)
        .filter(|p| p.len().is_multiple_of(20))
        .ok_or("the hybrid torrent's v1 piece hashes are malformed")?;
    let v1_pieces: Vec<[u8; 20]> = pieces.as_chunks::<20>().0.to_vec();

    // (path, length, offset) of each v1 file that holds data.
    let mut v1 = Vec::new();
    match bencode::dict_get(dict, b"files") {
        Some(list) => {
            let mut offset = 0u64;
            for entry in list_items(list) {
                let length = bencode::dict_get(entry, b"length")
                    .and_then(bencode::int)
                    .and_then(|n| u64::try_from(n).ok())
                    .ok_or("a v1 file has no length")?;
                let path: Vec<String> = bencode::dict_get(entry, b"path")
                    .map(|p| list_items(p).filter_map(bencode::string).map(|c| String::from_utf8_lossy(c).into_owned()).collect())
                    .unwrap_or_default();
                let attr = bencode::dict_get(entry, b"attr").and_then(bencode::string).unwrap_or_default();
                let padding = attr.contains(&b'p')
                    || path.first().is_some_and(|c| c == ".pad")
                    || path.last().is_some_and(|c| c.starts_with("_____padding_file_"));
                if !padding && length > 0 {
                    v1.push((path, length, offset));
                }
                offset += length;
            }
        }
        None => {
            let length = bencode::dict_get(dict, b"length")
                .and_then(bencode::int)
                .and_then(|n| u64::try_from(n).ok())
                .ok_or("the hybrid torrent has neither v1 files nor a length")?;
            v1.push((vec![info.name.clone()], length, 0));
        }
    }

    let v2: Vec<&V2File> = info.files.iter().filter(|f| f.length > 0).collect();
    if v1.len() != v2.len() {
        return differ(format!("{} files in v1, {} in v2", v1.len(), v2.len()));
    }
    let piece_length = info.piece_length as u64;
    for ((path, length, offset), f) in v1.iter().zip(&v2) {
        if *path != f.components || *length != f.length {
            return differ(format!("{} ({length} bytes) against {} ({} bytes)", path.join("/"), f.path(), f.length));
        }
        if !offset.is_multiple_of(piece_length) {
            return differ(format!("{} does not start on a piece boundary in v1", f.path()));
        }
    }
    let v2_pieces: u64 = v2.iter().map(|f| f.length.div_ceil(piece_length)).sum();
    if v1_pieces.len() as u64 != v2_pieces {
        return differ(format!("{} pieces in v1, {v2_pieces} in v2", v1_pieces.len()));
    }
    Ok(v1_pieces)
}

/// The items of a bencoded list, as borrowed slices.
fn list_items(data: &[u8]) -> impl Iterator<Item = &[u8]> {
    let mut i = 1;
    let valid = data.first() == Some(&b'l');
    std::iter::from_fn(move || {
        if !valid || data.get(i)? == &b'e' {
            return None;
        }
        let end = bencode::skip(data, i)?;
        let item = data.get(i..end)?;
        i = end;
        Some(item)
    })
}

// ------------------------------------------------------- v1-shaped view ---

/// Rewrite a v2 torrent into the v1 shape the engine knows how to drive.
///
/// librqbit models a torrent as a flat byte stream cut into pieces. v2 does
/// not: it hashes each file separately and starts every file on a piece
/// boundary. The two views are reconciled the same way a hybrid torrent does
/// it - with BEP 47 padding files, which the engine already understands and
/// hides from the file list.
///
/// The `pieces` blob is **filler**. It exists so the engine can compute a
/// piece count and index into something; every actual comparison goes through
/// [`V2Layout`]'s verifier, which checks the real merkle roots. Nothing here is ever
/// sent to a peer: it is a local driving model, and the genuine info dict is
/// kept in [`V2Info::info_bytes`] for metadata exchange.
pub fn synthetic_v1(meta: &V2Meta) -> Vec<u8> {
    // A whole .torrent. `substitute_info` needs the INFO DICT ALONE - the two
    // are one nesting level apart, and mixing them up parses as a torrent with
    // no `pieces`, which is exactly how a real v2 magnet failed.
    Ben::Dict(vec![(b"info".to_vec(), synthetic_v1_info_ben(meta))]).to_bytes()
}

/// Just the info dictionary, which is what BEP 9 delivers and what the engine
/// parses as `TorrentMetaV1Info`.
fn synthetic_v1_info_ben(meta: &V2Meta) -> super::torrent_create::Ben {

    let piece_length = meta.info.piece_length as u64;
    let mut files: Vec<Ben> = Vec::new();
    let last_real = meta
        .info.files
        .iter()
        .rposition(|f| f.length > 0)
        .unwrap_or(usize::MAX);

    for (i, f) in meta.info.files.iter().enumerate() {
        files.push(Ben::file_entry(f.length, &f.components));
        // Pad up to the next piece boundary, except after the final file with
        // data - the torrent legitimately ends mid-piece there, and padding it
        // would invent bytes that no peer has.
        if i == last_real || f.length == 0 {
            continue;
        }
        let pad = (piece_length - f.length % piece_length) % piece_length;
        if pad > 0 {
            files.push(Ben::pad_entry(pad));
        }
    }

    // A single-file torrent takes the v1 single-file form, named after its
    // file, so the engine writes it straight into the save folder as that
    // file; anything else is a directory named after the torrent, even with
    // one file in it (engine patch 0036 goes by the form).
    let (shape, name) = match meta.info.single_file() {
        Some(only) => ((b"length".to_vec(), Ben::Int(only.length as i64)), &only.components[0]),
        None => ((b"files".to_vec(), Ben::List(files)), &meta.info.name),
    };
    Ben::Dict(vec![
        shape,
        (b"name".to_vec(), Ben::s(name)),
        (
            b"piece length".to_vec(),
            Ben::Int(meta.info.piece_length as i64),
        ),
        (
            b"pieces".to_vec(),
            Ben::Bytes(vec![0u8; meta.layout.pieces.len() * 20]),
        ),
        (
            b"private".to_vec(),
            Ben::Int(if meta.info.private { 1 } else { 0 }),
        ),
    ])
}

/// Make a `.torrent` ready for the engine, by its shape. Installed as
/// `SessionOptions::torrent_bytes_hook` (engine patch 0031), so it runs on
/// EVERY add of a `.torrent` - the user's, every forget-and-re-add (recheck,
/// move, tracker edits) and session persistence restoring the torrent at
/// startup or after Preferences are applied. Each of those used to bring a
/// v2-only torrent back from its synthetic bytes, as a different torrent that
/// could never verify a piece.
///
/// - v1: unchanged.
/// - Hybrid: driven through its v1 half, the interoperable one, but announced
///   under its truncated v2 hash too - BEP 52 expects a hybrid client in BOTH
///   swarms. A [`Hybrid`] serves its hashes, fetches the `piece layers`
///   from v2 peers if the file came without them, and checks every piece
///   against both halves; one whose halves list different files is refused.
/// - v2-only: the engine is handed synthetic v1-shaped bytes, with the real
///   identity, info dict, piece verifier and hashes through the seams. It
///   keeps its real `.torrent` as the stored bytes, so the next re-add starts
///   from the original again.
pub fn apply(
    bytes: bytes::Bytes,
    opts: &mut librqbit::AddTorrentOptions,
) -> Result<bytes::Bytes, String> {
    let meta = match parse(&bytes) {
        Ok(Some(meta)) => meta,
        Ok(None) => return Ok(bytes),
        // A hybrid may leave out `piece layers` - a hybrid magnet's metadata
        // never has them - and its v1 half is complete without. Still in both
        // swarms, and the layers are fetched from v2 peers (see [`Hybrid`]).
        // spill and libtorrent take these too.
        Err(err) => {
            let info = bencode::dict_get(&bytes, b"info")
                .and_then(|info| parse_info_dict(info).ok().flatten())
                .filter(|info| info.has_v1)
                .ok_or(err.clone())?;
            tracing::info!("hybrid torrent without usable piece layers ({err}); fetching them from peers");
            opts.secondary_info_hash = Some(librqbit::Id20::new(info.truncated_info_hash()));
            let v1 = hybrid_v1_pieces(&info)?;
            install_hybrid(opts, Hybrid::new(info, v1, None));
            return Ok(bytes);
        }
    };
    let truncated = librqbit::Id20::new(meta.info.truncated_info_hash());
    if meta.info.has_v1 {
        tracing::debug!("hybrid torrent, also announcing as {}", truncated.as_string());
        opts.secondary_info_hash = Some(truncated);
        let v1 = hybrid_v1_pieces(&meta.info)?;
        install_hybrid(opts, Hybrid::new(meta.info.clone(), v1, Some(meta)));
        return Ok(bytes);
    }
    // Serving hashes is what lets someone else bootstrap this torrent from a
    // v2 magnet, and installing this is also what turns on the v2 handshake
    // bit. `None` only for a torrent with no data at all: nothing to serve.
    opts.hash_provider = Some(V2Hashes::new(&meta))
        .filter(|h| !h.is_empty())
        .map(|h| std::sync::Arc::new(h) as std::sync::Arc<dyn librqbit::HashProvider>);
    tracing::debug!(
        "v2-only torrent ({} files, {} pieces) as {}",
        meta.info.files.len(),
        meta.layout.pieces.len(),
        truncated.as_string()
    );
    // The engine takes the announce list from the bytes it is handed, and
    // `synthetic_v1` is an info dict and nothing else: without the file's own
    // trackers carried over, a v2-only torrent never announced to any of them.
    let mut synthetic = b"d".to_vec();
    for key in [&b"announce"[..], b"announce-list"] {
        if let Some(value) = bencode::dict_get(&bytes, key) {
            synthetic.extend_from_slice(format!("{}:", key.len()).as_bytes());
            synthetic.extend_from_slice(key);
            synthetic.extend_from_slice(value);
        }
    }
    synthetic.extend_from_slice(&synthetic_v1(&meta)[1..]);
    opts.override_info_hash = Some(truncated);
    opts.override_info_bytes = Some(meta.info.info_bytes.into());
    opts.override_torrent_bytes = Some(bytes);
    opts.piece_verifier = Some(std::sync::Arc::new(meta.layout));
    Ok(synthetic.into())
}

/// A hybrid serves and fetches hashes and checks pieces through one object,
/// so what it checks against is exactly what it has.
fn install_hybrid(opts: &mut librqbit::AddTorrentOptions, hybrid: Hybrid) {
    let hybrid = std::sync::Arc::new(hybrid);
    opts.hash_provider = Some(hybrid.clone());
    opts.piece_verifier = Some(hybrid);
}

// ---------------------------------------------------------------- magnet ---

/// The info hashes a magnet link carries.
#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub struct MagnetHashes {
    /// `urn:btih:` - 40 hex chars or 32 base32 chars.
    pub v1: Option<[u8; 20]>,
    /// `urn:btmh:` with the multihash prefix `1220` (sha2-256, 32 bytes).
    pub v2: Option<[u8; 32]>,
}

impl MagnetHashes {
    /// A link that names only a v2 torrent. It still resolves - see
    /// [`normalise_magnet`] and [`V2Magnet`] - but it needs the hash exchange
    /// on top of ordinary metadata download.
    pub fn is_v2_only(&self) -> bool {
        self.v1.is_none() && self.v2.is_some()
    }

    /// The identity the engine knows this torrent by: the v1 hash, or for a
    /// v2-only link its truncated v2 hash. `None` when the link names neither.
    pub fn wire_id(&self) -> Option<librqbit::Id20> {
        match (self.v1, self.v2) {
            (Some(v1), _) => Some(librqbit::Id20::new(v1)),
            (None, Some(v2)) => Some(librqbit::Id20::new(*v2.first_chunk().unwrap())),
            (None, None) => None,
        }
    }
}

/// Pull the info hashes out of a magnet URI.
///
/// Written here rather than taken from librqbit because its `Magnet` only
/// surfaces one of the two at a time and refuses a v2-only link outright, and
/// the Add flow needs to tell "no hash at all" apart from "a v2 hash we can
/// truncate".
pub fn magnet_hashes(uri: &str) -> MagnetHashes {
    let mut out = MagnetHashes::default();
    let Some(query) = uri.strip_prefix("magnet:?") else {
        return out;
    };
    for param in query.split('&') {
        let Some(value) = param.strip_prefix("xt=").or_else(|| param.strip_prefix("xt.1=")) else {
            continue;
        };
        if let Some(hex) = value.strip_prefix("urn:btih:") {
            if let Some(b) = decode_btih(hex) {
                out.v1 = Some(b);
            }
        } else if let Some(hex) = value.strip_prefix("urn:btmh:") {
            // Multihash: 0x12 = sha2-256, 0x20 = 32-byte digest. Anything else
            // is a hash function we cannot verify with, so it is not usable.
            let bytes = decode_hex(hex);
            if let Some(b) = bytes
                .as_deref()
                .and_then(|b| b.strip_prefix(&[0x12, 0x20][..]))
                .and_then(|b| <[u8; 32]>::try_from(b).ok())
            {
                out.v2 = Some(b);
            }
        }
    }
    out
}

/// Rewrite a magnet so the engine can read the info hash out of it.
///
/// Two things go wrong otherwise. librqbit only inspects the `xt` key, so a
/// hybrid magnet that puts its v1 hash in `xt.1` - which BEP 52 permits, and
/// which real clients emit - looks like a v2-only link and is refused. And a
/// v2-only link has no `btih` at all, though BEP 52 says exactly what its
/// 20-byte identity is: the SHA-256 info hash truncated. Promote that into
/// `xt` and the engine can join the swarm; [`V2Magnet`] handles the rest.
///
/// Returns the URI to hand over, unchanged when there is nothing to fix.
pub fn normalise_magnet(uri: &str) -> String {
    // v2-only: its wire identity IS the truncated hash. No hash we recognise:
    // hand it over unchanged and let the engine say so - it parses more
    // spellings of a magnet than this does.
    let Some(id) = magnet_hashes(uri).wire_id() else {
        return uri.to_string();
    };

    // Already in the form the engine reads: leave the string alone, so nothing
    // downstream sees a URI that differs from the one the user pasted.
    let hex = id.as_string();
    if uri.contains(&format!("xt=urn:btih:{hex}")) {
        return uri.to_string();
    }

    // Rebuild around the v1 hash, carrying over everything the engine uses.
    let mut out = format!("magnet:?xt=urn:btih:{hex}");
    if let Some(query) = uri.strip_prefix("magnet:?") {
        for param in query.split('&') {
            if param.starts_with("tr=") || param.starts_with("dn=") || param.starts_with("so=") {
                out.push('&');
                out.push_str(param);
            }
        }
    }
    out
}

/// A v1 info hash as a magnet spells it: 40 hex characters, or 32 of RFC 4648
/// base32 - which the engine's own parser reads, in upper case only.
fn decode_btih(s: &str) -> Option<[u8; 20]> {
    s.to_ascii_uppercase().parse::<librqbit::Id20>().ok().map(|id| id.0)
}

fn decode_hex(s: &str) -> Option<Vec<u8>> {
    if !s.len().is_multiple_of(2) {
        return None;
    }
    s.as_bytes()
        .chunks(2)
        .map(|p| u8::from_str_radix(std::str::from_utf8(p).ok()?, 16).ok())
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::bittorrent::scratch_dir;
    use crate::bittorrent::torrent_create::{CreateInput, TorrentVersion, build};

    /// Build a torrent for `payload` with our own writer, then read it back.
    /// Where piece `idx` starts within its own file. A file's pieces are
    /// contiguous in the layout and start again at 0 for every file.
    fn file_offset(meta: &V2Meta, idx: usize) -> usize {
        let pieces = &meta.layout.pieces;
        let first = pieces
            .iter()
            .position(|p| p.file_index == pieces[idx].file_index)
            .unwrap();
        (idx - first) * meta.info.piece_length as usize
    }

    fn round_trip(name: &str, payload: &[u8], piece_length: u32, version: TorrentVersion) -> V2Meta {
        let dir = scratch_dir(&format!("v2-{name}"));
        let file = dir.join("payload.bin");
        std::fs::write(&file, payload).unwrap();
        let built = build(&CreateInput {
            source: file.to_path_buf(),
            trackers: vec![],
            comment: String::new(),
            created_by: "test".into(),
            private: false,
            piece_length: Some(piece_length),
            version,
        })
        .unwrap();
        let meta = parse(&built)
            .expect("v2 torrent failed to parse")
            .expect("writer produced no meta version");
        let _ = std::fs::remove_dir_all(&dir);
        meta
    }

    /// The core claim of the module: every piece hash the writer recorded is
    /// reproduced by the verifier from the piece's real bytes.
    ///
    /// Sizes are chosen around the awkward boundaries - exactly one block, a
    /// partial trailing block, exactly one piece, a non-power-of-two block
    /// count - because those are where the padding rule changes.
    #[test]
    fn every_piece_verifies_against_its_own_bytes() {
        let pl = 4 * BLOCK as u32; // 64 KiB: 4 blocks per piece
        for &len in &[
            1usize,
            BLOCK - 1,
            BLOCK,
            BLOCK + 1,
            3 * BLOCK,
            4 * BLOCK,          // exactly one piece
            4 * BLOCK + 1,      // spills into a second piece
            6 * BLOCK,          // non-power-of-two block count
            8 * BLOCK,
            9 * BLOCK + 123,
        ] {
            let payload: Vec<u8> = (0..len).map(|i| (i * 31 + 7) as u8).collect();
            let meta = round_trip(&format!("len{len}"), &payload, pl, TorrentVersion::V2);

            assert_eq!(meta.info.files.len(), 1, "len={len}");
            assert_eq!(meta.info.files[0].length, len as u64, "len={len}");
            assert_eq!(
                meta.layout.pieces.len(),
                len.div_ceil(pl as usize),
                "wrong piece count for len={len}"
            );

            for (i, piece) in meta.layout.pieces.iter().enumerate() {
                let start = file_offset(&meta, i);
                let end = start + piece.real_len as usize;
                let got = piece_merkle_root(&payload[start..end], piece.pad_blocks);
                assert_eq!(
                    got, piece.hash,
                    "piece {i} of a {len}-byte file did not verify"
                );
            }
        }
    }

    /// A wrong byte must fail, or the check above proves nothing.
    #[test]
    fn a_corrupt_piece_does_not_verify() {
        let pl = 4 * BLOCK as u32;
        let mut payload: Vec<u8> = (0..(9 * BLOCK + 5)).map(|i| (i * 13) as u8).collect();
        let meta = round_trip("corrupt", &payload, pl, TorrentVersion::V2);

        payload[BLOCK * 5 + 3] ^= 0xff; // inside piece 1
        let p = &meta.layout.pieces[1];
        let start = file_offset(&meta, 1);
        let got = piece_merkle_root(&payload[start..start + p.real_len as usize], p.pad_blocks);
        assert_ne!(got, p.hash, "a flipped bit still verified");

        // ...and only that piece is affected.
        let p0 = &meta.layout.pieces[0];
        assert_eq!(
            piece_merkle_root(&payload[..p0.real_len as usize], p0.pad_blocks),
            p0.hash,
            "an untouched piece stopped verifying"
        );
    }

    /// Multi-file torrents are where the per-file alignment matters: piece
    /// indices must restart at each file rather than running across the join.
    #[test]
    fn files_are_piece_aligned() {
        let pl = 4 * BLOCK as u32;
        let dir = scratch_dir("v2-multi");
        let sub = dir.join("data");
        std::fs::create_dir_all(&sub).unwrap();
        // Deliberately not a multiple of the piece length: file "a" ends mid
        // piece, and "b" must still start on a fresh one.
        let a: Vec<u8> = (0..(5 * BLOCK)).map(|i| (i * 3) as u8).collect();
        let b: Vec<u8> = (0..(2 * BLOCK + 9)).map(|i| (i * 7) as u8).collect();
        std::fs::write(sub.join("a.bin"), &a).unwrap();
        std::fs::write(sub.join("b.bin"), &b).unwrap();

        let built = build(&CreateInput {
            source: sub.to_path_buf(),
            trackers: vec![],
            comment: String::new(),
            created_by: "test".into(),
            private: false,
            piece_length: Some(pl),
            version: TorrentVersion::V2,
        })
        .unwrap();
        let meta = parse(&built).unwrap().unwrap();
        let _ = std::fs::remove_dir_all(&dir);

        assert_eq!(meta.info.files.len(), 2);
        let payloads = [&a, &b];
        // a: 5 blocks over a 4-block piece = 2 pieces. b: 3 blocks = 1 piece.
        assert_eq!(meta.layout.pieces.len(), 3);
        assert_eq!(meta.layout.pieces[0].file_index, 0);
        assert_eq!(meta.layout.pieces[1].file_index, 0);
        assert_eq!(meta.layout.pieces[2].file_index, 1);

        // Each piece hashed from its own file's offset - so the second file's
        // first piece verifies only if it starts at that file's offset 0.
        for (i, p) in meta.layout.pieces.iter().enumerate() {
            let data = payloads[p.file_index];
            let start = file_offset(&meta, i);
            assert_eq!(
                piece_merkle_root(&data[start..start + p.real_len as usize], p.pad_blocks),
                p.hash,
                "file {} piece at {} did not verify",
                p.file_index,
                start
            );
        }
    }

    /// A hybrid must be recognised as carrying both, so the Add flow can keep
    /// preferring the v1 half.
    #[test]
    fn hybrid_is_flagged_and_v1_is_not_parsed() {
        let payload: Vec<u8> = (0..(5 * BLOCK)).map(|i| i as u8).collect();
        let hybrid = round_trip("hybrid", &payload, 4 * BLOCK as u32, TorrentVersion::Hybrid);
        assert!(hybrid.info.has_v1, "hybrid did not report a v1 half");

        let v2 = round_trip("v2only", &payload, 4 * BLOCK as u32, TorrentVersion::V2);
        assert!(!v2.info.has_v1, "v2-only reported a v1 half");

        // A plain v1 torrent is not this module's business.
        let dir = scratch_dir("v2-v1");
        let f = dir.join("payload.bin");
        std::fs::write(&f, &payload).unwrap();
        let built = build(&CreateInput {
            source: f.to_path_buf(),
            trackers: vec![],
            comment: String::new(),
            created_by: "test".into(),
            private: false,
            piece_length: Some(4 * BLOCK as u32),
            version: TorrentVersion::V1,
        })
        .unwrap();
        assert!(
            parse(&built).unwrap().is_none(),
            "a v1 torrent was parsed as v2"
        );
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// A hybrid without `piece layers` - the shape a hybrid magnet's metadata
    /// always has - is still a hybrid: both swarms, and nothing served until
    /// the layers have been fetched from a peer (see the hybrid tests below).
    /// It was refused outright, which after a restart meant losing the
    /// torrent.
    #[test]
    fn a_hybrid_without_piece_layers_is_still_a_hybrid() {
        let payload: Vec<u8> = (0..(5 * BLOCK)).map(|i| i as u8).collect();
        let hybrid = round_trip("bare-hybrid", &payload, 4 * BLOCK as u32, TorrentVersion::Hybrid);
        let bare = [b"d4:info".as_slice(), &hybrid.info.info_bytes, b"e"].concat();
        assert!(parse(&bare).is_err(), "the control: its layers really are missing");
        let mut opts = librqbit::AddTorrentOptions::default();
        let out = apply(bare.clone().into(), &mut opts).unwrap();
        assert_eq!(out, bare, "a hybrid is driven from its own bytes");
        assert_eq!(
            opts.secondary_info_hash.map(|h| h.0),
            Some(hybrid.info.truncated_info_hash()),
            "a hybrid without layers was not taken as a hybrid"
        );
        let provider = opts.hash_provider.expect("no way to fetch its layers");
        let wanted = provider.wanted();
        assert!(!wanted.is_empty(), "nothing asked for");
        assert!(provider.hashes_for(&wanted[0]).is_none(), "offered layers it does not have");
        let verifier = opts.piece_verifier.expect("no verifier for once the layers are in");
        assert!(verifier.hasher(0).is_none(), "checked against v2 before having it");
        assert!(opts.override_info_hash.is_none(), "taken as v2-only");
        // A v2-only torrent has no v1 half to fall back on: still refused.
        let v2 = round_trip("bare-v2", &payload, 4 * BLOCK as u32, TorrentVersion::V2);
        let bare = [b"d4:info".as_slice(), &v2.info.info_bytes, b"e"].concat();
        assert!(
            apply(bare.into(), &mut Default::default()).is_err(),
            "a v2-only torrent without layers was accepted"
        );
    }

    /// The truncated hash is what reaches trackers and the DHT, so it must be
    /// the first 20 bytes of the SHA-256 and nothing cleverer.
    #[test]
    fn truncated_info_hash_is_the_first_20_bytes() {
        let payload: Vec<u8> = (0..(2 * BLOCK)).map(|i| i as u8).collect();
        let meta = round_trip("trunc", &payload, 4 * BLOCK as u32, TorrentVersion::V2);
        assert_eq!(meta.info.truncated_info_hash()[..], meta.info.info_hash_v2[..20]);
        assert_eq!(meta.info.info_hash_v2, sha256(&meta.info.info_bytes));
    }

    /// Tampering with `piece layers` must be caught. It travels outside the
    /// info dict, so the info hash does not cover it - this check is the only
    /// thing standing between a peer and hashes of its own choosing.
    #[test]
    fn a_forged_piece_layer_is_rejected() {
        let pl = 4 * BLOCK as u32;
        let payload: Vec<u8> = (0..(9 * BLOCK)).map(|i| (i * 5) as u8).collect();
        let dir = scratch_dir("v2-forge");
        let file = dir.join("payload.bin");
        std::fs::write(&file, &payload).unwrap();
        let built = build(&CreateInput {
            source: file.to_path_buf(),
            trackers: vec![],
            comment: String::new(),
            created_by: "test".into(),
            private: false,
            piece_length: Some(pl),
            version: TorrentVersion::V2,
        })
        .unwrap();
        let _ = std::fs::remove_dir_all(&dir);

        // Flip a byte inside the piece layers blob. Its position is found by
        // searching for the real layer, so this stays correct if the writer's
        // key order changes.
        let good = parse(&built).unwrap().unwrap();
        let layer_hash = good.layout.pieces[0].hash;
        let pos = built
            .windows(32)
            .position(|w| w == layer_hash)
            .expect("piece layer hash not found in the torrent");
        let mut tampered = built.clone();
        tampered[pos + 5] ^= 0x01;

        let err = parse(&tampered).expect_err("a forged piece layer was accepted");
        assert!(
            err.contains("pieces root"),
            "unexpected rejection reason: {err}"
        );
    }

    /// The whole v1-shaped-view design rests on this: the engine's global
    /// piece index must be the index into `layout.pieces`. If the padding
    /// arithmetic is off by one piece anywhere, every piece after it verifies
    /// against the wrong hash - so this checks the total, not just the shape.
    #[test]
    fn the_synthetic_layout_has_exactly_the_v2_pieces() {
        let pl = 4 * BLOCK as u32;
        let dir = scratch_dir("v2-synth");
        let sub = dir.join("data");
        std::fs::create_dir_all(&sub).unwrap();
        // Sizes chosen so every padding case appears: a file ending mid-piece,
        // one ending exactly on a boundary, an empty file, and a final file
        // that must NOT be padded.
        let files: [(&str, usize); 4] = [
            ("a.bin", 5 * BLOCK),     // 2 pieces, ends mid-piece -> pad
            ("b.bin", 8 * BLOCK),     // 2 pieces, exact boundary -> no pad
            ("c.bin", 0),             // empty -> no pieces at all
            ("d.bin", 2 * BLOCK + 7), // 1 piece, last file -> no pad
        ];
        for (n, len) in files {
            let data: Vec<u8> = (0..len).map(|i| (i * 11 + n.len()) as u8).collect();
            std::fs::write(sub.join(n), &data).unwrap();
        }

        let built = build(&CreateInput {
            source: sub.to_path_buf(),
            trackers: vec![],
            comment: String::new(),
            created_by: "test".into(),
            private: false,
            piece_length: Some(pl),
            version: TorrentVersion::V2,
        })
        .unwrap();
        let meta = parse(&built).unwrap().unwrap();

        // 2 + 2 + 0 + 1
        assert_eq!(meta.layout.pieces.len(), 5, "unexpected v2 piece count");

        // Now the synthetic view: its total length, cut into pieces, must give
        // the same count.
        let synth = synthetic_v1(&meta);
        let info = crate::core::bencode::dict_get(&synth, b"info").unwrap();
        let list = bencode::dict_get(info, b"files").expect("synthetic info has no file list");
        let mut entries = Vec::new();
        let mut i = 1;
        while list[i] != b'e' {
            let end = bencode::skip(list, i).unwrap();
            entries.push(&list[i..end]);
            i = end;
        }
        let length = |e: &[u8]| bencode::int(bencode::dict_get(e, b"length").unwrap()).unwrap() as u64;
        let total: u64 = entries.iter().map(|e| length(e)).sum();
        assert_eq!(
            total.div_ceil(pl as u64) as usize,
            meta.layout.pieces.len(),
            "the synthetic layout has a different number of pieces than v2 does"
        );

        // And each real file must begin exactly on a piece boundary.
        let mut offset = 0u64;
        for e in &entries {
            let len = length(e);
            let is_pad = bencode::dict_get(e, b"attr").and_then(bencode::string) == Some(b"p");
            if !is_pad && len > 0 {
                assert_eq!(
                    offset % pl as u64,
                    0,
                    "a real file started {} bytes into a piece",
                    offset % pl as u64
                );
            }
            offset += len;
        }

        // The filler `pieces` blob has to agree on the count too, or the
        // engine's own bounds checks disagree with ours.
        let pieces = bencode::string(bencode::dict_get(info, b"pieces").unwrap()).unwrap();
        assert_eq!(pieces.len(), meta.layout.pieces.len() * 20);

        let _ = std::fs::remove_dir_all(&dir);
    }

    /// The seam itself: feed the engine's view of a piece (real bytes followed
    /// by the padding it invents) and check the verifier still says yes - and
    /// says no when a byte is wrong.
    #[test]
    fn the_verifier_accepts_padded_pieces_and_rejects_corruption() {
        use librqbit::PieceVerifier;

        let pl = 4 * BLOCK as u32;
        let payload: Vec<u8> = (0..(5 * BLOCK)).map(|i| (i * 17) as u8).collect();
        let meta = round_trip("verifier", &payload, pl, TorrentVersion::V2);
        let verifier = &meta.layout;

        assert_eq!(meta.layout.pieces.len(), 2);

        for (idx, piece) in meta.layout.pieces.iter().enumerate() {
            let start = file_offset(&meta, idx);
            let real = &payload[start..start + piece.real_len as usize];

            // The engine hands over a full piece: real bytes then padding.
            let mut h = verifier.hasher(idx as u32).unwrap();
            h.update(real);
            let padding = vec![0u8; pl as usize - real.len()];
            h.update(&padding);
            assert!(h.verify(), "piece {idx} failed with its padding attached");

            // Fed in small arbitrary slices, the answer must not change.
            let mut h = verifier.hasher(idx as u32).unwrap();
            for chunk in real.chunks(1000) {
                h.update(chunk);
            }
            h.update(&padding);
            assert!(h.verify(), "piece {idx} failed when fed in small chunks");
        }

        // One wrong byte in the first piece.
        let mut bad = payload.clone();
        bad[3] ^= 0xff;
        let mut h = verifier.hasher(0).unwrap();
        h.update(&bad[..meta.layout.pieces[0].real_len as usize]);
        assert!(!h.verify(), "a corrupt piece verified");

        // An index past the end is not ours to answer for.
        assert!(verifier.hasher(99).is_none());
    }

    #[test]
    fn magnet_hashes_are_read_from_both_urns() {
        let v1 = "magnet:?xt=urn:btih:cab507494d02ebb1178b38f2e9d7be299c86b862&dn=x";
        let h = magnet_hashes(v1);
        assert!(h.v1.is_some() && h.v2.is_none());

        let v2 = "magnet:?xt=urn:btmh:1220caf1e1c30e81cb361b9ee167c4aa64228a7fa4fa9f6105232b28ad099f3a302e";
        let h = magnet_hashes(v2);
        assert!(h.v1.is_none(), "a v2 magnet reported a v1 hash");
        assert_eq!(h.v2.map(|b| b[0]), Some(0xca));

        // Hybrid magnet: both urns present, v1 wins on the wire.
        let both = "magnet:?xt=urn:btih:cab507494d02ebb1178b38f2e9d7be299c86b862\
                    &xt.1=urn:btmh:1220caf1e1c30e81cb361b9ee167c4aa64228a7fa4fa9f6105232b28ad099f3a302e";
        let h = magnet_hashes(both);
        assert!(h.v1.is_some() && h.v2.is_some());

        // A multihash naming some other function is not something we can
        // verify with, so it must not be mistaken for a usable v2 hash.
        let sha3 = "magnet:?xt=urn:btmh:1620caf1e1c30e81cb361b9ee167c4aa64228a7fa4fa9f6105232b28ad099f3a302e";
        assert!(magnet_hashes(sha3).v2.is_none());

        assert_eq!(magnet_hashes("not a magnet"), MagnetHashes::default());
    }

    /// Build the full merkle tree for a payload, layer by layer, exactly as a
    /// seeder holds it. Returns `tree[0] = leaves`, `tree[n] = layer n`.
    fn full_tree(payload: &[u8]) -> Vec<Vec<[u8; 32]>> {
        let mut layer: Vec<[u8; 32]> = payload.chunks(BLOCK).map(sha256).collect();
        layer.resize(layer.len().next_power_of_two(), [0u8; 32]);
        let mut tree = vec![layer.clone()];
        while layer.len() > 1 {
            layer = layer.chunks(2).map(|p| hash_pair(&p[0], &p[1])).collect();
            tree.push(layer.clone());
        }
        tree
    }

    /// Answer a hash request out of the full tree, the way a seeding peer
    /// would: the requested run, then the uncle hashes upward.
    fn answer(
        tree: &[Vec<[u8; 32]>],
        plan: &librqbit_peer_protocol::HashRequest,
    ) -> (Vec<[u8; 32]>, Vec<[u8; 32]>) {
        let base_layer = &tree[plan.base_layer as usize];
        let start = plan.index as usize;
        let base = base_layer[start..start + plan.length as usize].to_vec();

        let mut proof = Vec::new();
        // The run's own root sits this far up; its siblings are the uncles.
        let first = plan.base_layer as usize + (plan.length as usize).ilog2() as usize;
        let mut pos = start / plan.length as usize;
        // libtorrent's count: the run's own subtree layers are implied.
        let uncles = (plan.proof_layers + 1).saturating_sub(plan.length.ilog2());
        for level in (first..).take(uncles as usize) {
            let sibling = if pos.is_multiple_of(2) { pos + 1 } else { pos - 1 };
            proof.push(tree[level][sibling]);
            pos /= 2;
        }
        (base, proof)
    }

    /// What a real v2 peer would do, both halves, with no network in it.
    ///
    /// The requests are the ones `plan_piece_layer_requests` produces - i.e.
    /// what NanoTorrent itself asks when resolving a v2 magnet - and the
    /// answers come from the SERVING path a peer asking us would reach. Each
    /// answer then has to fold back to the `pieces root` inside the info dict,
    /// which is the same check any correct client applies before trusting a
    /// hash. Passing means a libtorrent peer would accept it: the wire layout
    /// is already pinned by the message tests in the peer protocol crate, and
    /// the semantics are exactly this fold.
    #[test]
    fn we_answer_hash_requests_the_way_a_peer_can_verify() {
        use librqbit::HashProvider;

        let pl = 4 * BLOCK as u32;
        // 33 blocks: a padded tree and a short last piece, the two cases that
        // break naive folding.
        let payload: Vec<u8> = (0..(33 * BLOCK)).map(|i| (i * 19) as u8).collect();
        let meta = round_trip("serve", &payload, pl, TorrentVersion::V2);
        let root = meta.info.files[0].pieces_root.unwrap();
        let tree = full_tree(&payload);

        let provider = V2Hashes::new(&meta);
        assert!(!provider.is_empty(), "a 33-block file has a piece layer");

        for plan in plan_piece_layer_requests(root, payload.len() as u64, pl) {
            let hashes = provider
                .hashes_for(&plan)
                .expect("a planned request must be answerable");

            let (base, proof) = hashes.split_at(plan.length as usize);
            assert_eq!(
                proof.len(),
                (plan.proof_layers + 1 - plan.length.ilog2()) as usize,
                "wrong number of proof hashes"
            );
            assert!(
                verify_hashes(base, proof, plan.index, &root),
                "our own answer did not fold back to the pieces root"
            );

            // ...and byte-for-byte what a full tree gives. That is the
            // independent check: the serving path builds from the stored piece
            // layer, the oracle from the file itself.
            let (want_base, want_proof) = answer(&tree, &plan);
            assert_eq!(base, &want_base[..], "base run disagrees with the tree");
            assert_eq!(proof, &want_proof[..], "proof disagrees with the tree");
        }
    }

    /// The same for a file needing several requests, so the proof layers are
    /// non-empty and a wrong sibling would show up.
    #[test]
    fn a_multi_request_file_is_served_with_correct_proofs() {
        use librqbit::HashProvider;

        let pl = BLOCK as u32; // one block per piece: many piece-layer nodes
        let payload: Vec<u8> = (0..(600 * BLOCK)).map(|i| (i * 7) as u8).collect();
        let meta = round_trip("serve-multi", &payload, pl, TorrentVersion::V2);
        let root = meta.info.files[0].pieces_root.unwrap();
        let provider = V2Hashes::new(&meta);

        let plans = plan_piece_layer_requests(root, payload.len() as u64, pl);
        assert!(plans.len() > 1, "600 blocks should need several requests");
        assert!(plans.iter().all(|p| p.proof_layers > 0));

        let mut recovered = Vec::new();
        for plan in &plans {
            let hashes = provider.hashes_for(plan).expect("answerable");
            let (base, proof) = hashes.split_at(plan.length as usize);
            assert!(
                verify_hashes(base, proof, plan.index, &root),
                "run at index {} did not verify",
                plan.index
            );
            recovered.extend_from_slice(base);
        }
        for (i, piece) in meta.layout.pieces.iter().enumerate() {
            assert_eq!(recovered[i], piece.hash, "piece {i} disagrees");
        }
    }

    /// Everything we must refuse. A `hash reject` is a legal answer; a wrong
    /// hash is not, and these are the ways one could be produced.
    #[test]
    fn unanswerable_hash_requests_are_rejected_not_guessed() {
        use librqbit::HashProvider;

        let pl = 4 * BLOCK as u32;
        let payload: Vec<u8> = (0..(33 * BLOCK)).map(|i| (i * 19) as u8).collect();
        let meta = round_trip("reject", &payload, pl, TorrentVersion::V2);
        let root = meta.info.files[0].pieces_root.unwrap();
        let provider = V2Hashes::new(&meta);

        let good = librqbit_peer_protocol::HashRequest {
            pieces_root: root,
            base_layer: 2,
            index: 0,
            length: 16,
            proof_layers: 0,
        };
        assert!(provider.hashes_for(&good).is_some(), "the control failed");

        // A file we do not have.
        let mut other = good;
        other.pieces_root = [0xAB; 32];
        assert!(provider.hashes_for(&other).is_none(), "unknown pieces root");

        // The leaf layer: not in the .torrent at all, so not answered from
        // the tree - inventing them is exactly what must not happen. The data
        // answers them instead (`piece_for`, tested below).
        let leaves = librqbit_peer_protocol::HashRequest { base_layer: 0, ..good };
        assert!(provider.hashes_for(&leaves).is_none(), "leaf layer");
        let below = librqbit_peer_protocol::HashRequest { base_layer: 1, ..good };
        assert!(provider.hashes_for(&below).is_none(), "below the piece layer");

        // Lengths that are not a power of two. One is allowed - see
        // `libtorrents_own_requests_are_answered`.
        for length in [0u32, 3, 6] {
            let bad = librqbit_peer_protocol::HashRequest { length, ..good };
            assert!(
                provider.hashes_for(&bad).is_none(),
                "length {length} should be refused"
            );
        }

        // Index must be a multiple of length.
        let misaligned = librqbit_peer_protocol::HashRequest { index: 1, length: 4, ..good };
        assert!(provider.hashes_for(&misaligned).is_none(), "misaligned index");

        // Past the end of the layer.
        let past = librqbit_peer_protocol::HashRequest { index: 64, length: 16, ..good };
        assert!(provider.hashes_for(&past).is_none(), "past the end");

        // More proof layers than the tree has.
        let deep = librqbit_peer_protocol::HashRequest { proof_layers: 9, ..good };
        assert!(provider.hashes_for(&deep).is_none(), "impossible proof depth");
        // The peer's u32 at its largest: refused, not an overflow panic.
        let huge = librqbit_peer_protocol::HashRequest { proof_layers: u32::MAX, ..good };
        assert!(provider.hashes_for(&huge).is_none(), "u32::MAX proof layers");
        let one = librqbit_peer_protocol::HashRequest { length: 1, proof_layers: u32::MAX, ..good };
        assert!(provider.hashes_for(&one).is_none(), "u32::MAX proof layers, one hash");

        // More than libtorrent's 8192 in one go: refused even when it exists.
        // One flat layer stands in for a 16384-piece file - the cap comes
        // before any tree is looked at.
        let wide = V2Hashes {
            files: HashMap::from([(
                [1; 32],
                FileLayer {
                    tree: vec![vec![[0; 32]; 16384]],
                    piece_layer: 0,
                    first_piece: 0,
                    pieces: 16384,
                    length: 16384 * BLOCK as u64,
                },
            )]),
            piece_length: BLOCK as u32,
        };
        let at_cap = librqbit_peer_protocol::HashRequest {
            pieces_root: [1; 32],
            base_layer: 0,
            index: 0,
            length: 8192,
            proof_layers: 12,
        };
        assert_eq!(wide.hashes_for(&at_cap).map(|h| h.len()), Some(8192), "the control");
        let over = librqbit_peer_protocol::HashRequest { length: 16384, proof_layers: 13, ..at_cap };
        assert!(wide.hashes_for(&over).is_none(), "16384 hashes in one reply");
    }

    /// The requests libtorrent actually sends, answered with exactly the
    /// number of hashes it accepts. Not a round trip through our own planner:
    /// the shapes and counts are libtorrent's, from `hash_picker::pick_hashes`
    /// and `hash_picker::add_hashes` (v2.0.11 and RC_2_1), where
    /// `count + max(0, proof_layers - log2(count) + 1)` hashes is the only
    /// answer that is not thrown away.
    #[test]
    fn libtorrents_own_requests_are_answered() {
        use librqbit::HashProvider;
        let lt_count = |r: &librqbit_peer_protocol::HashRequest| {
            r.length as usize + (r.proof_layers + 1).saturating_sub(r.length.ilog2()) as usize
        };

        // A whole piece layer in one go: 16 nodes, proof_layers = log2(16) - 1.
        // This was rejected before, for any file of three or more pieces.
        let pl = 4 * BLOCK as u32;
        let payload: Vec<u8> = (0..(33 * BLOCK)).map(|i| (i * 19) as u8).collect();
        let meta = round_trip("lt-whole", &payload, pl, TorrentVersion::V2);
        let root = meta.info.files[0].pieces_root.unwrap();
        let whole = librqbit_peer_protocol::HashRequest {
            pieces_root: root,
            base_layer: 2,
            index: 0,
            length: 16,
            proof_layers: 3,
        };
        let got = V2Hashes::new(&meta).hashes_for(&whole).expect("libtorrent's request");
        assert_eq!(got.len(), lt_count(&whole), "libtorrent drops any other count");
        assert!(verify_hashes(&got, &[], 0, &root));

        // The second 512-run of a 1024-node layer: one uncle, the first run's root.
        let pl = BLOCK as u32;
        let payload: Vec<u8> = (0..(600 * BLOCK)).map(|i| (i * 7) as u8).collect();
        let meta = round_trip("lt-runs", &payload, pl, TorrentVersion::V2);
        let root = meta.info.files[0].pieces_root.unwrap();
        let provider = V2Hashes::new(&meta);
        let run = librqbit_peer_protocol::HashRequest {
            pieces_root: root,
            base_layer: 0,
            index: 512,
            length: 512,
            proof_layers: 9,
        };
        let got = provider.hashes_for(&run).expect("libtorrent's run request");
        assert_eq!(got.len(), lt_count(&run));
        let (base, proof) = got.split_at(512);
        assert!(verify_hashes(base, proof, 512, &root), "the run did not verify");

        // A single hash, as libtorrent 2.1 sends: its own sibling comes first.
        let tree = full_tree(&payload);
        let single = librqbit_peer_protocol::HashRequest { index: 37, length: 1, ..run };
        let got = provider.hashes_for(&single).expect("a single-hash request");
        assert_eq!(got.len(), lt_count(&single), "1 + proof_layers + 1");
        assert_eq!(got[0], tree[0][37]);
        assert_eq!(got[1], tree[0][36], "the first uncle is the hash's own sibling");
        assert!(verify_hashes(&got[..1], &got[1..], 37, &root));

        // And what we ask for ourselves gets the same count from libtorrent.
        for plan in plan_piece_layer_requests(root, payload.len() as u64, pl) {
            let got = provider.hashes_for(&plan).unwrap();
            assert_eq!(got.len(), lt_count(&plan), "our request, libtorrent's count");
            let (base, proof) = got.split_at(plan.length as usize);
            assert!(verify_hashes(base, proof, plan.index, &root));
        }
    }

    /// A file that fits in one piece has no piece layer, but its blocks still
    /// have hashes a peer may ask for, worked out from the piece itself - so
    /// a torrent of small files is served too, and says so in its handshake.
    #[test]
    fn a_one_piece_file_is_answered_from_its_data() {
        use librqbit::HashProvider;
        let pl = 16 * BLOCK as u32;
        let payload: Vec<u8> = (0..(3 * BLOCK)).map(|i| (i * 3) as u8).collect();
        let meta = round_trip("nolayer", &payload, pl, TorrentVersion::V2);
        let root = meta.info.files[0].pieces_root.unwrap();
        let provider = V2Hashes::new(&meta);
        assert!(!provider.is_empty(), "a one-piece file has hashes to serve");
        let tree = full_tree(&payload);
        // Its tree is four leaves deep (three blocks, padded): the whole of it
        // is the one piece.
        let request = librqbit_peer_protocol::HashRequest { pieces_root: root, base_layer: 0, index: 0, length: 4, proof_layers: 1 };
        assert!(provider.hashes_for(&request).is_none(), "below the piece layer, from the tree alone");
        assert_eq!(provider.piece_for(&request), Some(0));
        let got = provider.hashes_from_piece(&request, &piece_bytes(&payload, 0, pl as usize)).unwrap();
        let (base, proof) = answer(&tree, &request);
        assert_eq!(got, [base.clone(), proof.clone()].concat());
        assert!(verify_hashes(&base, &proof, 0, &root), "does not prove to the root");
    }

    /// A piece as the engine hands it over: the real bytes, then zeros out to
    /// the piece length (the alignment padding of a file's last piece).
    fn piece_bytes(payload: &[u8], k: usize, pl: usize) -> Vec<u8> {
        let mut v = payload[k * pl..((k + 1) * pl).min(payload.len())].to_vec();
        v.resize(pl, 0);
        v
    }

    /// Engine patch 0034, the 16 KiB leaf layer: below `piece layers`, worked
    /// out from the piece's own bytes, and the same answer a peer holding the
    /// whole tree would give - proved against `pieces root` the way the
    /// asking peer proves it. Every piece of a file with a padded tree and a
    /// short last piece, at every layer below the piece layer, as whole-piece
    /// runs and smaller ones, with the proof cut off at every depth.
    #[test]
    fn leaf_hashes_are_worked_out_from_the_piece_and_prove_to_the_root() {
        use librqbit::HashProvider;
        let bpp = 4usize;
        let pl = bpp * BLOCK;
        let payload: Vec<u8> = (0..(33 * BLOCK + 100)).map(|i| (i * 7 + 3) as u8).collect();
        let meta = round_trip("leaves", &payload, pl as u32, TorrentVersion::V2);
        let root = meta.info.files[0].pieces_root.unwrap();
        let tree = full_tree(&payload);
        let root_level = (tree.len() - 1) as u32;
        let provider = V2Hashes::new(&meta);
        let pieces = payload.len().div_ceil(pl);
        let mut checked = 0;
        for k in 0..pieces {
            let data = piece_bytes(&payload, k, pl);
            for base_layer in 0..bpp.ilog2() {
                let per_piece = bpp >> base_layer;
                let mut length = 1;
                while length <= per_piece {
                    for offset in (0..per_piece).step_by(length) {
                        let index = (k * per_piece + offset) as u32;
                        for proof_layers in 0..root_level - base_layer {
                            let request = librqbit_peer_protocol::HashRequest {
                                pieces_root: root,
                                base_layer,
                                index,
                                length: length as u32,
                                proof_layers,
                            };
                            assert!(provider.hashes_for(&request).is_none(), "{request:?}: answered without the data");
                            assert_eq!(provider.piece_for(&request), Some(k as u32), "{request:?}");
                            let got = provider.hashes_from_piece(&request, &data).unwrap_or_else(|| panic!("{request:?}: refused"));
                            let (base, proof) = answer(&tree, &request);
                            assert_eq!(got, [base.clone(), proof.clone()].concat(), "{request:?}");
                            if proof_layers == root_level - base_layer - 1 {
                                assert!(verify_hashes(&base, &proof, index, &root), "{request:?}: does not prove to the root");
                            }
                            checked += 1;
                        }
                    }
                    length *= 2;
                }
            }
        }
        assert!(checked > 500, "only {checked} requests tried");

        let whole = |index: u32| librqbit_peer_protocol::HashRequest {
            pieces_root: root,
            base_layer: 0,
            index,
            length: bpp as u32,
            proof_layers: root_level - 1,
        };
        // A bit flipped on the disk: refused, not vouched for.
        let mut bad = piece_bytes(&payload, 2, pl);
        bad[100] ^= 1;
        assert!(provider.hashes_from_piece(&whole(8), &bad).is_none(), "hashes for data that is not the piece");
        // Short of the piece's real bytes: refused.
        assert!(provider.hashes_from_piece(&whole(8), &bad[..BLOCK]).is_none(), "a short read was answered");
        // A run wider than one piece, past the file's data, misaligned, or of
        // another file: no piece answers it.
        let wide = librqbit_peer_protocol::HashRequest { length: 2 * bpp as u32, ..whole(0) };
        assert!(provider.piece_for(&wide).is_none(), "a run across two pieces");
        assert!(provider.piece_for(&whole((pieces * bpp) as u32)).is_none(), "the tree's padding past the data");
        let misaligned = librqbit_peer_protocol::HashRequest { index: 1, length: 2, ..whole(0) };
        assert!(provider.piece_for(&misaligned).is_none(), "an index that is not a multiple of the length");
        let other = librqbit_peer_protocol::HashRequest { pieces_root: [9; 32], ..whole(0) };
        assert!(provider.piece_for(&other).is_none(), "a file not in the torrent");
        // At or above the piece layer the tree answers; the data is not read.
        let layer = librqbit_peer_protocol::HashRequest { base_layer: bpp.ilog2(), length: 1, index: 0, ..whole(0) };
        assert!(provider.piece_for(&layer).is_none(), "read the disk for what the tree holds");
    }

    /// In a torrent of several files the engine's piece index runs on across
    /// them: the second file's pieces come after the first's.
    #[test]
    fn leaf_requests_name_the_engines_piece() {
        use librqbit::HashProvider;
        let pl = 2 * BLOCK;
        let dir = scratch_dir("v2-leaf-files");
        let src = dir.join("two");
        std::fs::create_dir_all(&src).unwrap();
        let a: Vec<u8> = (0..(5 * BLOCK)).map(|i| (i * 5) as u8).collect();
        let b: Vec<u8> = (0..(3 * BLOCK + 9)).map(|i| (i * 11) as u8).collect();
        std::fs::write(src.join("a.bin"), &a).unwrap();
        std::fs::write(src.join("b.bin"), &b).unwrap();
        let built = build(&CreateInput {
            source: src.clone(),
            trackers: vec![],
            comment: String::new(),
            created_by: "test".into(),
            private: false,
            piece_length: Some(pl as u32),
            version: TorrentVersion::V2,
        })
        .unwrap();
        let meta = parse(&built).unwrap().unwrap();
        let provider = V2Hashes::new(&meta);
        let file_b = meta.info.files.iter().find(|f| f.path() == "b.bin").unwrap();
        let tree = full_tree(&b);
        let request = librqbit_peer_protocol::HashRequest {
            pieces_root: file_b.pieces_root.unwrap(),
            base_layer: 0,
            index: 2,
            length: 2,
            proof_layers: (tree.len() - 2) as u32,
        };
        // a.bin has three pieces (0-2), so b.bin's second is the engine's 4.
        assert_eq!(provider.piece_for(&request), Some(4));
        let got = provider.hashes_from_piece(&request, &piece_bytes(&b, 1, pl)).unwrap();
        let (base, proof) = answer(&tree, &request);
        assert_eq!(got, [base, proof].concat());
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// A hybrid of `files` (name, bytes) at `pl`: the `.torrent`, and the v1
    /// byte stream the engine reads it as - every file but the last padded to
    /// a piece boundary.
    fn hybrid_of(tag: &str, files: &[(&str, Vec<u8>)], pl: usize) -> (Vec<u8>, Vec<u8>) {
        let dir = scratch_dir(&format!("v2-hybrid-{tag}"));
        let src = dir.join(tag);
        std::fs::create_dir_all(&src).unwrap();
        for (name, data) in files {
            std::fs::write(src.join(name), data).unwrap();
        }
        let built = build(&CreateInput {
            source: src,
            trackers: vec![],
            comment: String::new(),
            created_by: "test".into(),
            private: false,
            piece_length: Some(pl as u32),
            version: TorrentVersion::Hybrid,
        })
        .unwrap();
        let mut stream = Vec::new();
        for (i, (_, data)) in files.iter().enumerate() {
            stream.extend_from_slice(data);
            if i + 1 < files.len() {
                stream.resize(stream.len().next_multiple_of(pl), 0);
            }
        }
        let _ = std::fs::remove_dir_all(&dir);
        (built, stream)
    }

    /// `torrent` without its `piece layers`: what a hybrid magnet resolves to.
    fn without_layers(torrent: &[u8]) -> Vec<u8> {
        let info = bencode::dict_get(torrent, b"info").unwrap();
        [b"d4:info".as_slice(), info, b"e"].concat()
    }

    /// Feed one engine piece through a verifier.
    fn passes(verifier: &dyn librqbit::PieceVerifier, index: usize, piece: &[u8]) -> bool {
        let mut h = verifier.hasher(index as u32).expect("no hasher");
        h.update(piece);
        h.verify()
    }

    /// Two files (a short last piece, a pad between them) in 4-block pieces.
    fn two_files() -> Vec<(&'static str, Vec<u8>)> {
        vec![
            ("a.bin", (0..(9 * BLOCK + 300)).map(|i| (i * 13 + 1) as u8).collect()),
            ("b.bin", (0..(6 * BLOCK)).map(|i| (i * 17 + 5) as u8).collect()),
        ]
    }

    /// Fix 2: a hybrid that arrived without its layers asks v2 peers for them,
    /// one peer at a time per request, takes only answers that prove against
    /// each file's `pieces root` and that it asked for, and then serves them
    /// and checks every piece against BOTH halves.
    #[test]
    fn a_hybrid_fetches_its_layers_from_peers_then_checks_both_halves() {
        let pl = 4 * BLOCK;
        let files = two_files();
        let (built, stream) = hybrid_of("fetch", &files, pl);
        let full = parse(&built).unwrap().unwrap();
        let mut opts = librqbit::AddTorrentOptions::default();
        apply(without_layers(&built).into(), &mut opts).unwrap();
        let provider = opts.hash_provider.unwrap();
        let verifier = opts.piece_verifier.unwrap();

        let wanted = provider.wanted();
        assert!(!wanted.is_empty(), "asked for nothing");
        assert!(provider.wanted().is_empty(), "the same requests handed to a second peer at once");
        assert!(verifier.hasher(0).is_none(), "checked against v2 before having it");

        let tree_of = |root: [u8; 32]| {
            let i = full.info.files.iter().position(|f| f.pieces_root == Some(root)).unwrap();
            full_tree(&files.iter().find(|(n, _)| *n == full.info.files[i].path()).unwrap().1)
        };
        // Refused: hashes that do not prove, and an answer to a question we
        // did not ask (a layer of our choosing would still prove to the root).
        let first = wanted[0];
        let (base, proof) = answer(&tree_of(first.pieces_root), &first);
        let mut forged = [base.clone(), proof.clone()].concat();
        forged[0][0] ^= 1;
        provider.on_hashes(&first, &forged);
        let unasked = librqbit_peer_protocol::HashRequest { base_layer: 0, length: 4, index: 0, proof_layers: first.proof_layers + 2, ..first };
        let (ub, up) = answer(&tree_of(first.pieces_root), &unasked);
        provider.on_hashes(&unasked, &[ub, up].concat());
        assert!(provider.hashes_for(&first).is_none(), "a forged or unasked answer was taken");

        for request in &wanted {
            let (base, proof) = answer(&tree_of(request.pieces_root), request);
            provider.on_hashes(request, &[base, proof].concat());
        }
        assert!(provider.wanted().is_empty(), "still asking once everything arrived");
        let (base, proof) = answer(&tree_of(first.pieces_root), &first);
        assert_eq!(provider.hashes_for(&first), Some([base, proof].concat()), "fetched but not served");

        for (i, piece) in stream.chunks(pl).enumerate() {
            assert!(passes(&*verifier, i, piece), "piece {i} failed with both halves in");
        }
        // Bad data fails both halves: an ordinary bad piece, not a torrent
        // whose halves disagree.
        let mut bad = stream[..pl].to_vec();
        bad[5] ^= 1;
        assert!(!passes(&*verifier, 0, &bad), "a corrupt piece passed");
        let id = librqbit::Id20::new(sha1(&full.info.info_bytes)).as_string();
        assert!(taken(&id).is_empty(), "bad data taken for disagreeing halves");
    }

    /// A hybrid `.torrent` that carries its layers checks both halves from the
    /// first piece, and asks nobody for anything.
    #[test]
    fn a_hybrid_with_its_layers_checks_both_halves_at_once() {
        let pl = 4 * BLOCK;
        let files = two_files();
        let (built, stream) = hybrid_of("layers", &files, pl);
        let mut opts = librqbit::AddTorrentOptions::default();
        apply(built.into(), &mut opts).unwrap();
        assert!(opts.hash_provider.as_ref().unwrap().wanted().is_empty(), "asked for layers it has");
        let verifier = opts.piece_verifier.unwrap();
        for (i, piece) in stream.chunks(pl).enumerate() {
            assert!(passes(&*verifier, i, piece), "piece {i}");
        }
    }

    /// `torrent`'s info dict with `key`'s value replaced by `value` - the
    /// bytes, so a test can build a torrent no honest creator would.
    fn splice(info: &[u8], key: &[u8], value: &[u8]) -> Vec<u8> {
        let old = bencode::dict_get(info, key).unwrap();
        let at = old.as_ptr() as usize - info.as_ptr() as usize;
        [&info[..at], value, &info[at + old.len()..]].concat()
    }

    /// Fix 3: a hybrid whose v1 hashes were made from one set of bytes and
    /// its v2 hashes from another. Each half alone looks fine; every piece
    /// passes one and fails the other. Caught, and reported for the session
    /// to pause (`take_inconsistent`) - which data fails is no help: both
    /// swarms are serving what their half says.
    #[test]
    fn a_hybrid_whose_halves_disagree_is_caught() {
        let pl = 4 * BLOCK;
        let one: Vec<u8> = (0..(6 * BLOCK)).map(|i| (i * 3) as u8).collect();
        let other: Vec<u8> = (0..(6 * BLOCK)).map(|i| (i * 5 + 1) as u8).collect();
        let (a, stream_a) = hybrid_of("halves-a", &[("x.bin", one)], pl);
        let (b, stream_b) = hybrid_of("halves-b", &[("x.bin", other)], pl);
        let info_a = bencode::dict_get(&a, b"info").unwrap();
        let info_b = bencode::dict_get(&b, b"info").unwrap();
        let info = splice(info_a, b"file tree", bencode::dict_get(info_b, b"file tree").unwrap());
        let layers = bencode::dict_get(&b, b"piece layers").unwrap();
        let torrent = [b"d4:info".as_slice(), &info, b"12:piece layers", layers, b"e"].concat();

        let mut opts = librqbit::AddTorrentOptions::default();
        apply(torrent.into(), &mut opts).expect("the same files, so the layout check passes");
        let verifier = opts.piece_verifier.unwrap();
        let id = librqbit::Id20::new(sha1(&info)).as_string();

        assert!(!passes(&*verifier, 0, &stream_a[..pl]), "v1's data passed");
        assert_eq!(taken(&id), vec![id.clone()], "v1's data: not caught");
        assert!(!passes(&*verifier, 0, &stream_b[..pl]), "v2's data passed");
        assert_eq!(taken(&id), vec![id.clone()], "v2's data: not caught");
        // Caught once until taken, however many pieces show it.
        assert!(!passes(&*verifier, 1, &stream_a[pl..]));
        assert!(!passes(&*verifier, 0, &stream_a[..pl]));
        assert_eq!(taken(&id).len(), 1);
        // Another session's hybrid is left for that session.
        assert!(!passes(&*verifier, 0, &stream_b[..pl]));
        assert!(take_inconsistent(|_| false).is_empty());
        assert_eq!(taken(&id), vec![id]);
    }

    /// Layers added to a stored .torrent go where bencode puts them, before
    /// a `url-list`; every other entry - the info dict above all, whose bytes
    /// are the info hash - comes through byte for byte; old layers are
    /// replaced, and anything that is not a dict read to its end is left alone.
    #[test]
    fn layers_go_into_a_stored_torrent_at_their_place() {
        let info = b"d6:lengthi1e4:name1:x12:piece lengthi16384e6:pieces20:aaaaaaaaaaaaaaaaaaaae";
        let torrent = [b"d8:announce3:abc4:info".as_slice(), info, b"8:url-list3:uvwe"].concat();
        let layers = HashMap::from([([7u8; 32], vec![[1u8; 32], [2u8; 32]])]);
        let out = with_piece_layers(&torrent, &layers);
        let keys: Vec<&[u8]> = bencode::entries(&out).map(|(k, _)| k).collect();
        assert_eq!(keys, [b"announce".as_slice(), b"info", b"piece layers", b"url-list"]);
        assert_eq!(bencode::dict_get(&out, b"info"), Some(info.as_slice()));
        let got = bencode::dict_get(bencode::dict_get(&out, b"piece layers").unwrap(), &[7u8; 32]);
        assert_eq!(got.and_then(bencode::string), Some([[1u8; 32], [2u8; 32]].as_flattened()));

        let fewer = HashMap::from([([7u8; 32], vec![[3u8; 32]])]);
        let again = with_piece_layers(&out, &fewer);
        assert_eq!(bencode::entries(&again).count(), 4, "the old layers were not replaced");
        assert_eq!(again, with_piece_layers(&torrent, &fewer));

        assert_eq!(with_piece_layers(&torrent[..torrent.len() - 3], &layers), &torrent[..torrent.len() - 3]);
    }

    /// The disagreeing hybrids marked under `id` since the last call.
    fn taken(id: &str) -> Vec<String> {
        take_inconsistent(|b| b.id == id).into_iter().map(|b| b.id).collect()
    }

    /// Also fix 3, before a byte is read: a hybrid whose halves list
    /// different files - another length, another name, another order, or a
    /// file not on a piece boundary - is refused at the add, as libtorrent
    /// refuses it.
    #[test]
    fn a_hybrid_whose_halves_list_different_files_is_refused() {
        let pl = 4 * BLOCK;
        let data = |n: usize, m: usize| -> Vec<u8> { (0..n).map(|i| (i * m) as u8).collect() };
        let (good, _) = hybrid_of("files-good", &[("a.bin", data(5 * BLOCK, 3)), ("b.bin", data(2 * BLOCK, 7))], pl);
        let info = bencode::dict_get(&good, b"info").unwrap();
        assert!(apply(without_layers(&good).into(), &mut Default::default()).is_ok(), "the control");

        let mismatched = |tag: &str, files: &[(&str, Vec<u8>)]| {
            let (other, _) = hybrid_of(tag, files, pl);
            let tree = bencode::dict_get(bencode::dict_get(&other, b"info").unwrap(), b"file tree").unwrap();
            let bad = [b"d4:info".as_slice(), &splice(info, b"file tree", tree), b"e"].concat();
            apply(bad.into(), &mut Default::default()).expect_err(tag)
        };
        let longer = mismatched("files-longer", &[("a.bin", data(5 * BLOCK + 1, 3)), ("b.bin", data(2 * BLOCK, 7))]);
        assert!(longer.contains("describe different files"), "{longer}");
        mismatched("files-renamed", &[("a.bin", data(5 * BLOCK, 3)), ("c.bin", data(2 * BLOCK, 7))]);
        mismatched("files-fewer", &[("a.bin", data(5 * BLOCK, 3))]);

        // The v1 half without its padding: b.bin no longer starts on a piece
        // boundary, though every name and length agrees.
        let files = bencode::dict_get(info, b"files").unwrap();
        let unpadded: Vec<u8> = [b"l".as_slice()]
            .into_iter()
            .chain(list_items(files).filter(|f| bencode::dict_get(f, b"attr").is_none()))
            .chain([b"e".as_slice()])
            .flatten()
            .copied()
            .collect();
        let bad = [b"d4:info".as_slice(), &splice(info, b"files", &unpadded), b"e"].concat();
        let err = apply(bad.into(), &mut Default::default()).unwrap_err();
        assert!(err.contains("piece boundary"), "{err}");
    }

    /// The hash exchange end to end, without a network: plan the requests a
    /// magnet would need, answer them from the tree a seeder holds, and check
    /// the answers fold back to the `pieces root` in the info dict.
    #[test]
    fn a_peers_hash_answer_folds_back_to_the_pieces_root() {
        let pl = 4 * BLOCK as u32; // 4 blocks per piece
        // 33 blocks: not a power of two, so the tree is padded and the last
        // piece is short - both of the cases that break naive folding.
        let payload: Vec<u8> = (0..(33 * BLOCK)).map(|i| (i * 19) as u8).collect();
        let meta = round_trip("hashreq", &payload, pl, TorrentVersion::V2);
        let root = meta.info.files[0].pieces_root.unwrap();
        let tree = full_tree(&payload);
        assert_eq!(*tree.last().unwrap(), vec![root], "test tree disagrees");

        let plans = plan_piece_layer_requests(root, payload.len() as u64, pl);
        assert_eq!(plans.len(), 1, "one request should cover 64 nodes");
        let plan = plans[0];
        assert_eq!(plan.base_layer, 2, "piece layer is 2 above the leaves");
        assert_eq!(plan.length, 16, "64 padded leaves / 4 per piece");
        assert_eq!(plan.proof_layers, 3, "log2(16) - 1: the run spans the whole tree");

        let (base, proof) = answer(&tree, &plan);
        assert!(
            verify_hashes(&base, &proof, plan.index, &root),
            "an honest answer was rejected"
        );

        // The real piece hashes are the first ceil(len/piece) of the run.
        let want = payload.len().div_ceil(pl as usize);
        for (i, piece) in meta.layout.pieces.iter().enumerate().take(want) {
            assert_eq!(base[i], piece.hash, "piece {i} hash disagrees with the layer");
        }

        // One flipped hash must fail.
        let mut bad = base.clone();
        bad[3][0] ^= 0xff;
        assert!(
            !verify_hashes(&bad, &proof, plan.index, &root),
            "a forged hash was accepted"
        );
    }

    /// A file big enough to need several requests exercises the proof layers,
    /// which the single-request case above skips entirely.
    #[test]
    fn a_multi_request_layer_verifies_with_its_proofs() {
        let pl = BLOCK as u32; // 1 block per piece -> lots of piece-layer nodes
        let payload: Vec<u8> = (0..(600 * BLOCK)).map(|i| (i * 7) as u8).collect();
        let tree = full_tree(&payload);
        let root = *tree.last().unwrap().first().unwrap();

        let plans = plan_piece_layer_requests(root, payload.len() as u64, pl);
        assert!(plans.len() > 1, "600 blocks should need several requests");
        assert!(
            plans.iter().all(|p| p.proof_layers > 0),
            "a partial run must carry proofs"
        );

        let mut layer = Vec::new();
        for plan in &plans {
            let (base, proof) = answer(&tree, plan);
            assert!(
                verify_hashes(&base, &proof, plan.index, &root),
                "run at index {} was rejected",
                plan.index
            );
            layer.extend_from_slice(&base);
        }
        assert_eq!(layer.len(), 1024, "1024 padded leaves at one block a piece");
        assert_eq!(layer[..600], tree[0][..600], "recovered layer is wrong");

        // A proof from the wrong position must not verify.
        let (base, _) = answer(&tree, &plans[0]);
        let (_, wrong_proof) = answer(&tree, &plans[1]);
        assert!(
            !verify_hashes(&base, &wrong_proof, plans[0].index, &root),
            "a mismatched proof was accepted"
        );
    }

    /// The entire v2 magnet path, with the network replaced by a tree.
    ///
    /// This is the flow the engine drives in `peer_info_reader`: verify the
    /// info dict, ask for the piece layers, feed the answers back, then parse
    /// the substituted model and verify pieces against it. A magnet has none
    /// of the `piece layers` a `.torrent` carries, so every hash here came
    /// over the wire and had to be proved against `pieces root`.
    #[test]
    fn a_v2_magnet_resolves_from_nothing_but_its_info_hash() {
        use librqbit::{MetadataInterceptor, PieceVerifier};

        let pl = 4 * BLOCK as u32;
        let dir = scratch_dir("v2-magnetflow");
        let sub = dir.join("d");
        std::fs::create_dir_all(&sub).unwrap();
        // One file needing several piece-layer nodes, and one small enough to
        // need none at all - the two paths through hash_requests.
        let big: Vec<u8> = (0..(33 * BLOCK)).map(|i| (i * 19) as u8).collect();
        let small: Vec<u8> = (0..(2 * BLOCK)).map(|i| (i * 3) as u8).collect();
        std::fs::write(sub.join("big.bin"), &big).unwrap();
        std::fs::write(sub.join("small.bin"), &small).unwrap();

        let built = build(&CreateInput {
            source: sub.to_path_buf(),
            trackers: vec![],
            comment: String::new(),
            created_by: "test".into(),
            private: false,
            piece_length: Some(pl),
            version: TorrentVersion::V2,
        })
        .unwrap();

        // All a magnet gives us: the info dict (over BEP 9) and the hash.
        let full = parse(&built).unwrap().unwrap();
        let info_bytes = full.info.info_bytes.clone();
        let info_hash = librqbit::Id20::new(full.info.truncated_info_hash());

        let magnet = V2Magnet::default();

        assert!(
            magnet.verify_info(&info_bytes, info_hash),
            "the real info dict failed its own hash check"
        );
        assert!(
            !magnet.verify_info(&info_bytes, librqbit::Id20::new([0u8; 20])),
            "a wrong info hash was accepted"
        );

        let requests = magnet.hash_requests(&info_bytes).unwrap();
        assert!(!requests.is_empty(), "no piece layers were requested");
        // Only the big file needs a layer; the small one fits in a piece.
        let big_root = full.info.files.iter().find(|f| f.path() == "big.bin").unwrap();
        assert!(
            requests.iter().all(|r| r.pieces_root == big_root.pieces_root.unwrap()),
            "a layer was requested for a file that does not need one"
        );

        // Nothing to serve yet: until the layers verify, every request is
        // rejected rather than answered from a half-built tree.
        assert!(
            librqbit::HashProvider::hashes_for(&magnet, &requests[0]).is_none(),
            "served hashes before having them"
        );

        // Answer them the way a seeding peer would.
        let tree = full_tree(&big);
        let mut done = false;
        for (i, r) in requests.iter().enumerate() {
            let (base, proof) = answer(&tree, r);
            let mut all = base.clone();
            all.extend_from_slice(&proof);
            done = magnet.on_hashes(r, &all).unwrap();
            assert_eq!(
                done,
                i == requests.len() - 1,
                "completion was reported at the wrong request"
            );
        }
        assert!(done, "the exchange never completed");

        // The engine parses this as an INFO DICT, not as a whole torrent -
        // asserting the wrong one here is what let a real v2 magnet fail with
        // "missing field `pieces`" while this test passed.
        let substituted = magnet.substitute_info(&info_bytes).unwrap();
        let raw: librqbit::TorrentMetaV1Info<librqbit::ByteBuf> =
            ::bencode::from_bytes(&substituted)
                .expect("substitute_info must return the info dict alone");
        let info = raw.validate().unwrap();
        assert_eq!(
            info.lengths().total_pieces() as usize,
            full.layout.pieces.len(),
            "the substituted model has a different piece count"
        );

        // And the collected layers verify real data.
        let payloads = [&big, &small];
        for (idx, piece) in full.layout.pieces.iter().enumerate() {
            let data = payloads[piece.file_index];
            let start = file_offset(&full, idx);
            let real = &data[start..start + piece.real_len as usize];
            let mut h = magnet.hasher(idx as u32).expect("no hasher for a real piece");
            h.update(real);
            h.update(&vec![0u8; pl as usize - real.len()]);
            assert!(h.verify(), "piece {idx} failed against the fetched layers");
        }

        // Served from now on, exactly as a seeder of the .torrent would.
        let served = librqbit::HashProvider::hashes_for(&magnet, &requests[0]).unwrap();
        let (base, proof) = answer(&tree, &requests[0]);
        assert_eq!(served, [base, proof].concat(), "served hashes disagree with the tree");

        // Stored: the engine's plain .torrent with the fetched layers added,
        // which a restart then reads as a complete v2-only torrent - the same
        // identity, the same pieces, and layers to serve.
        let plain = [b"d4:info".as_slice(), &info_bytes, b"e"].concat();
        let stored = magnet.torrent_bytes(plain.into()).unwrap();
        let again = parse(&stored).unwrap().expect("the stored bytes are a v2 torrent");
        let hashes = |m: &V2Meta| m.layout.pieces.iter().map(|p| p.hash).collect::<Vec<_>>();
        assert_eq!(hashes(&again), hashes(&full), "the stored layers differ");
        let mut opts = librqbit::AddTorrentOptions::default();
        apply(stored, &mut opts).unwrap();
        assert_eq!(opts.override_info_hash, Some(info_hash), "restored under another hash");
        assert!(opts.hash_provider.is_some(), "restored with nothing to serve");

        let _ = std::fs::remove_dir_all(&dir);
    }

    /// A peer that answers with hashes for data of its own choosing must be
    /// caught - `piece layers` is not covered by the info hash.
    /// A magnet's info dict comes from a peer. One claiming a file of 2^62
    /// bytes in 16 KiB pieces would have planned 2^39 hash requests - a hang
    /// and then an abort - before anything else looked at it.
    #[test]
    fn a_v2_info_dict_with_absurdly_many_pieces_is_refused() {
        let dict = |length: u64| {
            let mut d = format!("d9:file treed7:big.bind0:d6:lengthi{length}e11:pieces root32:").into_bytes();
            d.extend_from_slice(&[7u8; 32]);
            d.extend_from_slice(b"eee12:meta versioni2e4:name3:big12:piece lengthi16384ee");
            d
        };
        let err = parse_info_dict(&dict(1 << 62)).expect_err("2^48 pieces were accepted");
        assert!(err.contains("pieces"), "{err}");
        assert!(parse_info_dict(&dict(1 << 30)).unwrap().is_some(), "a 1 GiB file was refused");
    }

    #[test]
    fn a_magnet_rejects_forged_hashes() {
        use librqbit::MetadataInterceptor;

        let pl = 4 * BLOCK as u32;
        let payload: Vec<u8> = (0..(33 * BLOCK)).map(|i| (i * 11) as u8).collect();
        let meta = round_trip("magnetforge", &payload, pl, TorrentVersion::V2);

        let magnet = V2Magnet::default();
        let requests = magnet.hash_requests(&meta.info.info_bytes).unwrap();
        assert!(!requests.is_empty());

        let tree = full_tree(&payload);
        let r = &requests[0];
        let (mut base, proof) = answer(&tree, r);
        base[2][0] ^= 0xff; // one hash swapped for something else
        let mut all = base;
        all.extend_from_slice(&proof);

        let err = magnet
            .on_hashes(r, &all)
            .expect_err("forged hashes were accepted");
        assert!(
            err.to_string().contains("pieces root"),
            "unexpected reason: {err}"
        );

        // Too few hashes must also be refused rather than read past the end.
        assert!(magnet.on_hashes(r, &[]).is_err());

        // Hashes nobody asked for: a one-hash "run" whose only hash is the
        // file's root verifies with no proof at all. Kept, it would be a run
        // the magnet never planned, and the magnet could never complete.
        let root = r.pieces_root;
        let unasked = librqbit_peer_protocol::HashRequest { length: 1, index: 7, proof_layers: 0, ..*r };
        assert!(!magnet.on_hashes(&unasked, &[root]).unwrap(), "an unrequested run completed the magnet");
        // A real run with one proof hash too many is refused too.
        let (base, mut proof) = answer(&tree, r);
        proof.push(root);
        assert!(magnet.on_hashes(r, &[base, proof].concat()).is_err(), "an over-long proof was accepted");
        // And the genuine answers still complete it.
        let mut done = false;
        for r in &requests {
            let (base, proof) = answer(&tree, r);
            done = magnet.on_hashes(r, &[base, proof].concat()).unwrap();
        }
        assert!(done, "the genuine answers no longer complete the magnet");
    }

    /// The bytes handed to the engine for a v2-only torrent carry the file's
    /// announce list, tiers and all. The engine reads trackers from those
    /// bytes, and the synthetic info dict alone left a v2-only torrent with
    /// none - it never announced, so nobody could ever find it or be found.
    #[test]
    fn a_v2_only_torrent_keeps_its_trackers() {
        let dir = scratch_dir("v2-trackers");
        let file = dir.join("payload.bin");
        std::fs::write(&file, vec![7u8; 3 * BLOCK]).unwrap();
        let built = build(&CreateInput {
            source: file.to_path_buf(),
            trackers: vec!["http://a.example/announce".into(), "http://b.example/announce".into()],
            comment: String::new(),
            created_by: "test".into(),
            private: false,
            piece_length: Some(BLOCK as u32),
            version: TorrentVersion::V2,
        })
        .unwrap();

        let synthetic = apply(built.clone().into(), &mut Default::default()).unwrap();
        for key in [&b"announce"[..], b"announce-list"] {
            assert!(bencode::dict_get(&built, key).is_some(), "the control: the file has {key:?}");
            assert_eq!(bencode::dict_get(&synthetic, key), bencode::dict_get(&built, key));
        }
        // Still the synthetic info dict, not the real one.
        assert!(bencode::dict_get(bencode::dict_get(&synthetic, b"info").unwrap(), b"pieces").is_some());        let _ = std::fs::remove_dir_all(dir);
    }

    /// A v2-only torrent, through the REAL engine, with the data already on
    /// disk: the initial check must verify every piece and report complete.
    ///
    /// The unit tests above prove the merkle arithmetic. This proves the
    /// arithmetic is actually reached - that the verifier is installed, that
    /// the synthetic layout lines up with what the engine reads off disk, and
    /// that the file lands where the torrent says it should.
    #[tokio::test]
    async fn a_v2_only_torrent_verifies_through_the_engine() {
        let dir = scratch_dir("v2-engine-v2");
        let payload: Vec<u8> = (0..(5 * BLOCK)).map(|i| (i * 29) as u8).collect();
        let file = dir.join("payload.bin");
        std::fs::write(&file, &payload).unwrap();

        let built = build(&CreateInput {
            source: file.to_path_buf(),
            trackers: vec![],
            comment: String::new(),
            created_by: "test".into(),
            private: false,
            piece_length: Some(4 * BLOCK as u32),
            version: TorrentVersion::V2,
        })
        .unwrap();

        let mut opts = librqbit::AddTorrentOptions::default();
        let synthetic = apply(built.clone().into(), &mut opts).unwrap();
        let wire_hash = opts.override_info_hash.expect("not recognised as v2-only");

        let session = librqbit::Session::new_with_opts(
            dir.clone(),
            librqbit::SessionOptions {
                dht: None,
                listen: None,
                disable_trackers: true,
                persistence: None,
                ..Default::default()
            },
        )
        .await
        .unwrap();

        let handle = session
            .add_torrent(
                librqbit::AddTorrent::from_bytes(synthetic),
                Some(librqbit::AddTorrentOptions { overwrite: true, ..opts }),
            )
            .await
            .unwrap()
            .into_handle()
            .unwrap();

        // The identity on the wire is the truncated SHA-256, not the hash of
        // the synthetic bytes the engine was handed.
        assert_eq!(handle.info_hash(), wire_hash);

        let done = tokio::time::timeout(
            std::time::Duration::from_secs(60),
            handle.wait_until_completed(),
        )
        .await;

        let stats = handle.stats();
        assert!(
            done.is_ok(),
            "initial check did not complete: {}/{} bytes, {:?}",
            stats.progress_bytes,
            stats.total_bytes,
            stats.state
        );
        done.unwrap().unwrap();

        // Where the data has to be: the torrent names one file, so it is that
        // file - NOT a directory of the same name containing it.
        assert!(
            file.exists(),
            "the engine did not use the file already on disk"
        );
        assert_eq!(std::fs::read(&file).unwrap(), payload, "data was rewritten");

        session.stop().await;
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// Three files of one length: the v1 layout gives each of the first two a
    /// pad of the same size, so two padding entries share the path `.pad/<n>`.
    /// librqbit-core before 9.1.0 refused that as "duplicate filenames in
    /// torrent"; libtorrent and Deluge accept it.
    #[tokio::test]
    async fn equal_length_files_add_despite_matching_pad_names() {
        let dir = scratch_dir("v2-equal-pads");
        let src = dir.join("same");
        std::fs::create_dir_all(&src).unwrap();
        for name in ["a.txt", "b.txt", "c.txt"] {
            std::fs::write(src.join(name), b"12345").unwrap();
        }
        let built = build(&CreateInput {
            source: src.clone(),
            trackers: vec![],
            comment: String::new(),
            created_by: "test".into(),
            private: false,
            piece_length: None,
            version: TorrentVersion::V2,
        })
        .unwrap();
        let mut opts = librqbit::AddTorrentOptions::default();
        let synthetic = apply(built.clone().into(), &mut opts).unwrap();
        assert!(opts.override_info_hash.is_some(), "not recognised as v2-only");
        let session = librqbit::Session::new_with_opts(
            dir.clone(),
            librqbit::SessionOptions {
                dht: None,
                listen: None,
                disable_trackers: true,
                persistence: None,
                ..Default::default()
            },
        )
        .await
        .unwrap();
        let added = session
            .add_torrent(
                librqbit::AddTorrent::from_bytes(synthetic),
                Some(librqbit::AddTorrentOptions { list_only: true, ..opts }),
            )
            .await;
        assert!(added.is_ok(), "refused: {:#}", added.err().unwrap());
        session.stop().await;
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// Seeds a v2-only torrent of small files on 127.0.0.1:46991 for an
    /// outside client - libtorrent 2.0.11 - to download, and writes the
    /// .torrent beside the data. Stops after `NT_SEED_SECS` (default 90).
    ///
    ///   cargo test --bin nanotorrent-gui seeds_v2_for_an_outside_client -- --ignored --nocapture
    #[tokio::test]
    #[ignore = "waits for an outside client to download from it"]
    async fn seeds_v2_for_an_outside_client() {
        let _ = tracing_subscriber::fmt()
            .with_env_filter(
                tracing_subscriber::EnvFilter::try_from_default_env()
                    .unwrap_or_else(|_| "librqbit=debug".into()),
            )
            .with_writer(std::io::stderr)
            .try_init();
        let dir = scratch_dir("v2-seed-outside");
        let src = dir.join("small");
        std::fs::create_dir_all(&src).unwrap();
        for (name, len) in [("a.txt", 5usize), ("b.txt", 5), ("c.txt", 700), ("d.txt", 5)] {
            std::fs::write(src.join(name), vec![b'x'; len]).unwrap();
        }
        let built = build(&CreateInput {
            source: src.clone(),
            trackers: vec![],
            comment: String::new(),
            created_by: "test".into(),
            private: false,
            piece_length: Some(BLOCK as u32),
            version: TorrentVersion::V2,
        })
        .unwrap();
        let out = std::env::var("NT_SEED_TORRENT").unwrap_or_else(|_| dir.join("small.torrent").display().to_string());
        std::fs::write(&out, &built).unwrap();
        let mut opts = librqbit::AddTorrentOptions::default();
        let synthetic = apply(built.clone().into(), &mut opts).unwrap();
        assert!(opts.override_info_hash.is_some(), "not recognised as v2-only");
        let session = librqbit::Session::new_with_opts(
            dir.clone(),
            librqbit::SessionOptions {
                dht: None,
                disable_trackers: true,
                disable_local_service_discovery: true,
                persistence: None,
                listen: Some(librqbit::ListenerOptions {
                    listen_addr: (std::net::Ipv4Addr::LOCALHOST, 46991).into(),
                    enable_upnp_port_forwarding: false,
                    ..Default::default()
                }),
                ..Default::default()
            },
        )
        .await
        .unwrap();
        let handle = session
            .add_torrent(
                librqbit::AddTorrent::from_bytes(synthetic),
                Some(librqbit::AddTorrentOptions { overwrite: true, ..opts }),
            )
            .await
            .unwrap()
            .into_handle()
            .unwrap();
        handle.wait_until_completed().await.unwrap();
        eprintln!("SEEDING {out}");
        let secs = std::env::var("NT_SEED_SECS").ok().and_then(|s| s.parse().ok()).unwrap_or(90);
        tokio::time::sleep(std::time::Duration::from_secs(secs)).await;
        session.stop().await;
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// The same, multi-file - which is the case where the layout could go
    /// wrong.
    ///
    /// The engine inserts the torrent name as a containing directory when the
    /// info dict has the multi-file form (patch 0036). Our synthetic dict
    /// takes the single-file form only for BEP 52's single-file torrent - one
    /// file at the root - so that one gets no subfolder and anything with a
    /// directory does. This pins the second half of that.
    #[tokio::test]
    async fn a_multi_file_v2_torrent_lands_in_the_right_places() {
        let dir = scratch_dir("v2-engine-v2-multi");
        let src = dir.join("payload");
        std::fs::create_dir_all(src.join("sub")).unwrap();
        let a: Vec<u8> = (0..(5 * BLOCK)).map(|i| (i * 13) as u8).collect();
        let b: Vec<u8> = (0..(2 * BLOCK + 77)).map(|i| (i * 7) as u8).collect();
        std::fs::write(src.join("a.bin"), &a).unwrap();
        std::fs::write(src.join("sub").join("b.bin"), &b).unwrap();

        let built = build(&CreateInput {
            source: src.to_path_buf(),
            trackers: vec![],
            comment: String::new(),
            created_by: "test".into(),
            private: false,
            piece_length: Some(4 * BLOCK as u32),
            version: TorrentVersion::V2,
        })
        .unwrap();
        let mut opts = librqbit::AddTorrentOptions::default();
        let synthetic = apply(built.clone().into(), &mut opts).unwrap();
        assert!(opts.override_info_hash.is_some(), "not recognised as v2-only");
        assert_eq!(parse(&built).unwrap().unwrap().info.files.len(), 2);

        // Output folder is the PARENT: the engine adds "payload" itself.
        let session = librqbit::Session::new_with_opts(
            dir.clone(),
            librqbit::SessionOptions {
                dht: None,
                listen: None,
                disable_trackers: true,
                persistence: None,
                ..Default::default()
            },
        )
        .await
        .unwrap();

        let handle = session
            .add_torrent(
                librqbit::AddTorrent::from_bytes(synthetic),
                Some(librqbit::AddTorrentOptions { overwrite: true, ..opts }),
            )
            .await
            .unwrap()
            .into_handle()
            .unwrap();

        let done = tokio::time::timeout(
            std::time::Duration::from_secs(60),
            handle.wait_until_completed(),
        )
        .await;
        let stats = handle.stats();
        assert!(
            done.is_ok(),
            "did not verify: {}/{} bytes, {:?}",
            stats.progress_bytes,
            stats.total_bytes,
            stats.state
        );
        done.unwrap().unwrap();

        // The existing files were recognised in place - nothing was written to
        // a doubled-up path like payload/payload/a.bin.
        assert_eq!(std::fs::read(src.join("a.bin")).unwrap(), a);
        assert_eq!(std::fs::read(src.join("sub").join("b.bin")).unwrap(), b);
        assert!(
            !src.join("payload").exists(),
            "the torrent name was applied twice"
        );

        session.stop().await;
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// A REAL v2-only magnet, against the live swarm.
    ///
    /// This is the one thing no amount of local testing can stand in for. The
    /// whole v2 magnet path has to work against peers we did not write:
    ///
    /// 1. join the swarm under the SHA-256 hash truncated to 20 bytes,
    /// 2. fetch the info dict over BEP 9 and accept it - the engine's own
    ///    check is SHA-1 and would reject it,
    /// 3. fetch `piece layers`, which are NOT in the info dict, using the
    ///    BEP 52 hash messages,
    /// 4. verify every answer against the file's `pieces root`,
    /// 5. download and hash-check pieces against the layers we collected.
    ///
    /// Run with:
    ///   cargo test --bin nanotorrent-gui a_real_v2_magnet -- --ignored --nocapture
    #[tokio::test]
    #[ignore = "joins a real BitTorrent v2 swarm over the network"]
    async fn a_real_v2_magnet_resolves_against_the_live_swarm() {
        const URI: &str = "magnet:?xt=urn:btmh:1220caf1e1c30e81cb361b9ee167c4aa64228a7fa4fa9f6105232b28ad099f3a302e&dn=bittorrent-v2-test";

        let _ = tracing_subscriber::fmt()
            .with_env_filter(
                tracing_subscriber::EnvFilter::try_from_default_env()
                    .unwrap_or_else(|_| "nanotorrent=debug,librqbit=info".into()),
            )
            .with_writer(std::io::stderr)
            .try_init();

        let hashes = magnet_hashes(URI);
        assert!(hashes.is_v2_only(), "the fixture is not a v2-only magnet");

        let fixed = normalise_magnet(URI);
        let want: String = hashes.v2.unwrap()[..20]
            .iter()
            .map(|b| format!("{b:02x}"))
            .collect();
        assert!(
            fixed.contains(&format!("xt=urn:btih:{want}")),
            "not promoted to the truncated hash: {fixed}"
        );
        eprintln!("joining swarm as {want}");

        let dir = scratch_dir("v2-live-v2-magnet");
        let magnet = std::sync::Arc::new(V2Magnet::default());

        // DHT on: the magnet carries no trackers, so it is the only way to
        // find anyone. A listener too, so peers can reach back.
        let session = librqbit::Session::new_with_opts(
            dir.clone(),
            librqbit::SessionOptions {
                dht: Some(Default::default()),
                listen: Some(Default::default()),
                persistence: None,
                ..Default::default()
            },
        )
        .await
        .unwrap();

        let added = tokio::time::timeout(
            std::time::Duration::from_secs(240),
            session.add_torrent(
                librqbit::AddTorrent::from_url(fixed),
                Some(librqbit::AddTorrentOptions {
                    overwrite: true,
                    metadata_interceptor: Some(magnet.clone()),
                    piece_verifier: Some(magnet.clone()),
                    ..Default::default()
                }),
            ),
        )
        .await;

        let handle = match added {
            Err(_) => panic!("timed out before the metadata resolved - no peers, or the hash exchange never completed"),
            Ok(Err(e)) => panic!("add failed: {e:#}"),
            Ok(Ok(r)) => r.into_handle().unwrap(),
        };

        // Step 1-4 are done by here: the info dict was accepted, the piece
        // layers were fetched and each verified against its pieces root.
        let meta = handle.metadata.load_full().expect("no metadata after add");
        eprintln!(
            "resolved: name={:?} files={} total={} pieces={}",
            handle.name(),
            meta.file_infos.len(),
            meta.file_infos.iter().map(|f| f.len).sum::<u64>(),
            meta.lengths().total_pieces()
        );
        for f in meta.file_infos.iter().take(10) {
            eprintln!("  {} ({} bytes)", f.relative_filename.display(), f.len);
        }

        // Step 5: pieces must actually verify against the layers we fetched.
        //
        // Deliberately NOT "download the whole thing": the torrent is 1.45 GiB
        // and pulling it on every run would be a poor test. What has to be
        // true is that real pieces from real peers pass the merkle check - a
        // single verified piece proves the layers are right, because a wrong
        // layer fails every piece rather than some of them.
        //
        // (Run once to completion by hand: it reached 1.43 GiB of 1.45 GiB in
        // 300s before this assertion was relaxed, all of it verified.)
        let piece_len = meta.lengths().default_piece_length() as u64;
        let deadline = tokio::time::Instant::now() + std::time::Duration::from_secs(180);
        let mut verified = 0u64;
        while tokio::time::Instant::now() < deadline {
            tokio::time::sleep(std::time::Duration::from_secs(5)).await;
            verified = handle.stats().progress_bytes;
            if verified >= piece_len * 4 {
                break;
            }
        }
        let stats = handle.stats();
        eprintln!(
            "verified {} bytes of {} ({} pieces), state {:?}",
            verified,
            stats.total_bytes,
            verified / piece_len.max(1),
            stats.state
        );
        assert!(
            verified >= piece_len,
            "not one piece verified against the fetched layers ({verified} bytes)"
        );

        session.stop().await;
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// Is the DHT actually healthy on this machine?
    ///
    /// Separates "our lookup is broken" from "that swarm has nobody in it",
    /// which are indistinguishable from a magnet that resolves nothing. On
    /// Windows this used to be the former: the DHT socket died on the first
    /// ICMP unreachable (see the sockets patch), so the routing table never
    /// grew past whatever was loaded from cache.
    #[tokio::test]
    #[ignore = "talks to the real DHT"]
    async fn the_dht_is_alive() {
        let dir = scratch_dir("v2-dht-health");
        let session = librqbit::Session::new_with_opts(
            dir.clone(),
            librqbit::SessionOptions {
                dht: Some(Default::default()),
                listen: Some(Default::default()),
                persistence: None,
                ..Default::default()
            },
        )
        .await
        .unwrap();

        let dht = session.get_dht().expect("no DHT").clone();
        let mut last = 0usize;
        for i in 0..12 {
            tokio::time::sleep(std::time::Duration::from_secs(5)).await;
            let s = dht.stats();
            eprintln!(
                "t+{:>3}s  routing table {}  outstanding {}",
                (i + 1) * 5,
                s.routing_table_size,
                s.outstanding_requests
            );
            last = s.routing_table_size;
        }
        session.stop().await;
        let _ = std::fs::remove_dir_all(&dir);

        assert!(
            last > 50,
            "the routing table only reached {last} nodes - the DHT is not working"
        );
    }

    /// Ask the DHT directly whether anyone is holding a given info hash.
    ///
    /// The last step in telling a broken client from an empty swarm: this
    /// bypasses everything of ours except the hash itself.
    #[tokio::test]
    #[ignore = "queries the real DHT for peers"]
    async fn who_has_this_infohash() {
        use futures::StreamExt;

        // Defaults to the libtorrent v2 test torrent's truncated hash.
        let hex = std::env::var("NT_INFOHASH")
            .unwrap_or_else(|_| "caf1e1c30e81cb361b9ee167c4aa64228a7fa4fa".into());
        let bytes: Vec<u8> = (0..20)
            .map(|i| u8::from_str_radix(&hex[i * 2..i * 2 + 2], 16).unwrap())
            .collect();
        let id = librqbit::Id20::new(bytes.try_into().unwrap());
        eprintln!("asking the DHT who has {hex}");

        let dir = scratch_dir("v2-dht-peers");
        let session = librqbit::Session::new_with_opts(
            dir.clone(),
            librqbit::SessionOptions {
                dht: Some(Default::default()),
                listen: Some(Default::default()),
                persistence: None,
                ..Default::default()
            },
        )
        .await
        .unwrap();
        let dht = session.get_dht().expect("no DHT").clone();

        let mut stream = dht.get_peers(id, None);
        let mut found = 0usize;
        let deadline = tokio::time::Instant::now() + std::time::Duration::from_secs(90);
        loop {
            match tokio::time::timeout_at(deadline, stream.next()).await {
                Err(_) => break,
                Ok(None) => break,
                Ok(Some(addr)) => {
                    found += 1;
                    if found <= 10 {
                        eprintln!("  peer: {addr}");
                    }
                }
            }
        }
        eprintln!("DHT returned {found} peers for {hex}");
        session.stop().await;
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// Hybrid magnets must work whichever way round the two urns are written -
    /// BEP 52 allows both, and the engine only ever looks at `xt`.
    #[test]
    fn hybrid_magnets_are_normalised_whichever_way_round() {
        let v1hex = "cab507494d02ebb1178b38f2e9d7be299c86b862";
        let v2hex = "1220caf1e1c30e81cb361b9ee167c4aa64228a7fa4fa9f6105232b28ad099f3a302e";

        // v1 first: nothing to do, and the string must come back untouched.
        let a = format!("magnet:?xt=urn:btih:{v1hex}&xt.1=urn:btmh:{v2hex}&dn=x&tr=udp%3A%2F%2Ft");
        assert_eq!(normalise_magnet(&a), a);

        // v2 first: this is the one the engine refuses today.
        let b = format!("magnet:?xt=urn:btmh:{v2hex}&xt.1=urn:btih:{v1hex}&dn=x&tr=udp%3A%2F%2Ft");
        let fixed = normalise_magnet(&b);
        assert!(
            fixed.starts_with(&format!("magnet:?xt=urn:btih:{v1hex}")),
            "v1 hash was not promoted to xt: {fixed}"
        );
        assert!(fixed.contains("dn=x"), "display name was dropped: {fixed}");
        assert!(
            fixed.contains("tr=udp%3A%2F%2Ft"),
            "tracker was dropped: {fixed}"
        );
        assert!(!fixed.contains("btmh"), "the v2 urn should not survive");

        // A base32 v1 hash is promoted to hex, which is what the engine reads.
        let b32 = "magnet:?xt=urn:btih:ZK2QOSKNALV3CF4LHDZOTV56FGOINODC";
        assert_eq!(
            normalise_magnet(b32),
            format!("magnet:?xt=urn:btih:{v1hex}")
        );

        // v2-only: promoted to its truncated identity, which is what BEP 52
        // says the swarm is keyed by.
        let v2only = format!("magnet:?xt=urn:btmh:{v2hex}&dn=y");
        let fixed = normalise_magnet(&v2only);
        let want: String = magnet_hashes(&v2only).v2.unwrap()[..20]
            .iter()
            .map(|b| format!("{b:02x}"))
            .collect();
        assert!(
            fixed.starts_with(&format!("magnet:?xt=urn:btih:{want}")),
            "v2-only was not promoted to its truncated hash: {fixed}"
        );
        assert!(fixed.contains("dn=y"), "display name was dropped: {fixed}");

        // Unrecognised: passed through, so the engine gets to report it.
        assert_eq!(normalise_magnet("magnet:?dn=x"), "magnet:?dn=x");
    }

    /// A `file tree` nested deep enough to exhaust the stack is refused by
    /// the bencode depth guard before the walk recurses into it.
    #[test]
    fn a_nesting_bomb_file_tree_is_refused() {
        let depth = 100_000;
        let info = [
            &b"d12:meta versioni2e9:file tree"[..],
            &b"d1:a".repeat(depth),
            &b"e".repeat(depth + 1),
        ]
        .concat();
        assert!(parse_info_dict(&info).is_err());
    }

    #[test]
    fn base32_info_hashes_decode() {
        // Same hash, both spellings.
        let hex = "magnet:?xt=urn:btih:cab507494d02ebb1178b38f2e9d7be299c86b862";
        let b32 = "magnet:?xt=urn:btih:ZK2QOSKNALV3CF4LHDZOTV56FGOINODC";
        assert_eq!(magnet_hashes(hex).v1, magnet_hashes(b32).v1);
    }

    /// Path components that would escape the download folder are refused.
    #[test]
    fn traversal_in_the_file_tree_is_refused() {
        // Assembled here rather than written out: the writer cannot produce
        // one of these, and hand-written bencode with a raw 32-byte hash in it
        // is too easy to get subtly wrong.
        let mut leaf = Vec::new();
        leaf.extend_from_slice(b"d6:lengthi1e11:pieces root32:");
        leaf.extend_from_slice(&[0u8; 32]);
        leaf.push(b'e');

        let mut info = Vec::new();
        info.extend_from_slice(b"d9:file treed2:..d7:payloadd0:");
        info.extend_from_slice(&leaf);
        info.extend_from_slice(b"eee"); // closes "payload", "..", the file tree
        info.extend_from_slice(b"12:meta versioni2e4:name1:x12:piece lengthi16384e");
        info.push(b'e'); //                closes the info dict

        let mut evil = Vec::new();
        evil.extend_from_slice(b"d4:info");
        evil.extend_from_slice(&info);
        evil.push(b'e');

        let err = parse(&evil).expect_err("a traversal path was accepted");
        assert!(err.contains("illegal path component"), "got: {err}");
    }
}
