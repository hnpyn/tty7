//! Client-side kitty-graphics image store (issue #213).
//!
//! The daemon lifts image transmissions, placements, and deletes out of the PTY
//! byte stream and forwards them out-of-band as compact frames
//! (`DaemonMsg::Image` / `DaemonMsg::PlaceImage` / `DaemonMsg::DeleteImage` —
//! see [`tty7_core::core::kitty_graphics`]). This module is the client end: it
//! decodes each frame into a GPUI [`RenderImage`], caches transmitted images by
//! id for reuse by `a=p` and `U=1` Unicode placeholders, tracks direct and
//! virtual placements, and hands a lightweight snapshot to the paint path so
//! the element can blit them over the character grid.
//!
//! # Why anchor by absolute row
//!
//! A direct placement's position has to survive scrolling. A kitty image is
//! placed at the cursor cell as it stood when its command appeared in the
//! stream; once recorded, the grid keeps scrolling under it. We store the row
//! as an absolute index from the top of scrollback (`history_size -
//! display_offset + cursor_line`) and convert back to a screen row at paint
//! time (`anchor_row - history_size + display_offset`, the inverse conversion).
//! Below the scrollback limit — where a pane spends most of its life — this is
//! exact; past it the anchor drifts by the (unobservable) discard count, and a
//! browser that redraws every frame corrects it on the next transmit anyway.
//!
//! Virtual placements (`U=1`) avoid scroll drift entirely: their on-screen
//! position is carried directly by `U+10EEEE` placeholder cells in the terminal
//! grid itself.
//!
//! GPUI's sprite atlas expects **BGRA** pixels (it swaps R↔B when caching an
//! `image` crate `RgbaImage` — see `gpui::img`), so [`decode`] does the swap once
//! at ingest; the [`RenderImage`] is uploaded verbatim thereafter.

use std::collections::{HashMap, VecDeque};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Condvar, Mutex};
use std::thread::JoinHandle;

use gpui::RenderImage;
use image::{Frame, RgbaImage};
use smallvec::SmallVec;

use tty7_core::core::kitty_graphics::{Image, ImageDelete, ImagePlacement, WireFormat};

/// Cap on direct placements retained at once. A browser deletes-then-transmits
/// every frame, so the live set is tiny; this only bounds a sender that
/// transmits without ever deleting, dropping the oldest rather than growing
/// without limit.
const MAX_IMAGES: usize = 256;

/// Cap on stored (cached) images retained per pane.
const MAX_STORED_IMAGES: usize = 256;

/// Cap on decoded RGBA bytes retained in the stored-image cache per pane.
const MAX_STORED_BYTES: usize = 256 * 1024 * 1024;

/// Cap on virtual placements (`U=1`) retained per pane.
const MAX_VIRTUAL_PLACEMENTS: usize = MAX_IMAGES * 4;

/// Cap on pending direct `a=p` placements waiting on an in-flight `a=t` decode.
const MAX_PENDING_DIRECT: usize = 64;

/// One image directly placed on the grid (`a=T` or `a=p` with `U=0`), ready to blit.
#[derive(Clone)]
pub struct PlacedImage {
    /// Decoded pixels as a GPUI render image (BGRA, one frame).
    pub data: Arc<RenderImage>,
    /// Row index from the top of scrollback at placement time — the position
    /// anchor. See the module docs for when it stops being exact.
    pub anchor_row: i64,
    /// Column of the top-left cell.
    pub anchor_col: usize,
    /// Source pixel dimensions, for deriving the cell span when the sender did
    /// not give an explicit one.
    pub width_px: u32,
    pub height_px: u32,
    /// Explicit cell span the sender requested (`c=` / `r=`); 0 means "derive
    /// from the pixel size and the cell size at paint time".
    pub cols: u32,
    pub rows: u32,
    /// The kitty image id (`i=`), image number (`I=`), and placement id (`p=`),
    /// for targeted deletes. `id == 0 && number == 0` is an anonymous image,
    /// removable only by a delete-all.
    pub id: u32,
    pub number: u32,
    pub placement: u32,
    /// Set immediately before the paint path hands this frame to GPUI. Frames
    /// replaced before their first paint have no atlas allocation to evict and
    /// can release their pixel buffer immediately. Shared with the owning
    /// [`StoredImage`] when both exist so retirement tracks atlas residency
    /// across all live references.
    pub painted: Arc<AtomicBool>,
}

/// A decoded image retained in the pane's cache for reuse by `a=p` or `U=1`
/// Unicode placeholders.
#[derive(Clone)]
pub struct StoredImage {
    pub id: u32,
    pub number: u32,
    pub data: Arc<RenderImage>,
    pub width_px: u32,
    pub height_px: u32,
    pub byte_size: usize,
    pub painted: Arc<AtomicBool>,
    /// Monotonic counter set on upload only, for resolving `I=` (image number)
    /// to the most recently uploaded image per the Kitty spec.
    pub created_seq: u64,
    /// Monotonic counter bumped on upload and placement, for LRU eviction.
    pub last_used: u64,
}

/// A virtual placement (`U=1`) rendered wherever `U+10EEEE` placeholder cells
/// reference `(id, placement)`.
#[derive(Clone, Copy, Debug)]
pub struct VirtualPlacement {
    pub id: u32,
    pub placement: u32,
    pub cols: u32,
    pub rows: u32,
    seq: u64,
}

impl PartialEq for VirtualPlacement {
    fn eq(&self, other: &Self) -> bool {
        self.id == other.id
            && self.placement == other.placement
            && self.cols == other.cols
            && self.rows == other.rows
    }
}

impl Eq for VirtualPlacement {}

/// A non-virtual `a=p` (`U=0`) that arrived while its `a=t` was still queued or
/// decoding on [`DecodeWorker`]. Materialized into `placed` as soon as the
/// image finishes decoding.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
struct PendingDirectPlacement {
    placement: ImagePlacement,
    anchor_row: i64,
    anchor_col: usize,
}

fn find_virtual_placement(
    virtual_placements: &HashMap<(u32, u32), VirtualPlacement>,
    id: u32,
    placement: u32,
) -> Option<&VirtualPlacement> {
    if let Some(vp) = virtual_placements.get(&(id, placement)) {
        return Some(vp);
    }
    // When placeholder cells omit underline color (`placement == 0`) and no
    // explicit `(id, 0)` virtual placement was registered, fall back to a
    // unique virtual placement for `id` if one exists.
    if placement == 0 {
        let mut found = None;
        for (&(vp_id, _), vp) in virtual_placements {
            if vp_id == id {
                if found.is_some() {
                    return None;
                }
                found = Some(vp);
            }
        }
        return found;
    }
    None
}

/// Full snapshot of a pane's placements and stored image metadata (test helper).
#[cfg(test)]
#[derive(Clone, Default)]
pub struct ImageSnapshot {
    pub placed: Vec<PlacedImage>,
    stored: HashMap<u32, StoredImage>,
    virtual_placements: HashMap<(u32, u32), VirtualPlacement>,
}

#[cfg(test)]
impl ImageSnapshot {
    pub fn is_empty(&self) -> bool {
        self.placed.is_empty() && self.stored.is_empty() && self.virtual_placements.is_empty()
    }

    pub fn stored(&self, id: u32) -> Option<&StoredImage> {
        self.stored.get(&id)
    }

    pub fn virtual_placement(&self, id: u32, placement: u32) -> Option<&VirtualPlacement> {
        find_virtual_placement(&self.virtual_placements, id, placement)
    }
}

/// A pane's stored images, placements, and retired render images awaiting atlas
/// eviction, shared between the reader/decode threads (writers) and the paint
/// path (reader).
///
/// `retired` is the other half of the fix for a browser that repaints at 60fps:
/// each transmitted frame becomes a fresh [`RenderImage`] with a new atlas id,
/// so the *previous* frame's GPU tile has to be dropped or the sprite atlas
/// grows without bound (see [`take_retired`](ImageStore::take_retired)). The
/// reader can't touch the atlas — that needs `&mut Window` — so it parks the
/// superseded `Arc`s here once no live `stored` or `placed` entry references
/// them, and the paint path drains and drops them.
struct StoreInner {
    placed: Vec<PlacedImage>,
    stored: HashMap<u32, StoredImage>,
    stored_bytes: usize,
    max_stored_bytes: usize,
    virtual_placements: HashMap<(u32, u32), VirtualPlacement>,
    max_virtual_placements: usize,
    pending_direct: Vec<PendingDirectPlacement>,
    retired: Vec<Arc<RenderImage>>,
    lru_clock: u64,
    created_seq: u64,
    vp_seq: u64,
    next_synthetic_id: u32,
}

impl Default for StoreInner {
    fn default() -> Self {
        Self {
            placed: Vec::new(),
            stored: HashMap::new(),
            stored_bytes: 0,
            max_stored_bytes: MAX_STORED_BYTES,
            virtual_placements: HashMap::new(),
            max_virtual_placements: MAX_VIRTUAL_PLACEMENTS,
            pending_direct: Vec::new(),
            retired: Vec::new(),
            lru_clock: 0,
            created_seq: 0,
            vp_seq: 0,
            next_synthetic_id: u32::MAX,
        }
    }
}

impl StoreInner {
    fn next_clock(&mut self) -> u64 {
        self.lru_clock = self.lru_clock.wrapping_add(1);
        self.lru_clock
    }

    fn next_created_seq(&mut self) -> u64 {
        self.created_seq = self.created_seq.wrapping_add(1);
        self.created_seq
    }

    fn next_vp_seq(&mut self) -> u64 {
        self.vp_seq = self.vp_seq.wrapping_add(1);
        self.vp_seq
    }

    fn alloc_synthetic_id(&mut self) -> u32 {
        loop {
            let candidate = self.next_synthetic_id;
            self.next_synthetic_id = self.next_synthetic_id.wrapping_sub(1);
            if candidate != 0 && !self.stored.contains_key(&candidate) {
                return candidate;
            }
        }
    }

    fn find_stored_key(&self, id: u32, number: u32) -> Option<u32> {
        if id != 0 {
            return self.stored.contains_key(&id).then_some(id);
        }
        if number != 0 {
            // Per the Kitty protocol, `I=` resolves to the most recently
            // uploaded image with that number (not most recently accessed).
            return self
                .stored
                .values()
                .filter(|s| s.number == number)
                .max_by_key(|s| s.created_seq)
                .map(|s| s.id);
        }
        None
    }

    fn push_placed(
        &mut self,
        img: PlacedImage,
        removed: &mut Vec<(Arc<RenderImage>, Arc<AtomicBool>)>,
    ) {
        if img.id != 0 {
            self.placed.retain(|p| {
                let same = p.id == img.id && p.placement == img.placement;
                if same {
                    removed.push((p.data.clone(), p.painted.clone()));
                }
                !same
            });
        }
        self.placed.push(img);
        let overflow = self.placed.len().saturating_sub(MAX_IMAGES);
        if overflow > 0 {
            for p in self.placed.drain(..overflow) {
                removed.push((p.data, p.painted));
            }
        }
    }

    fn insert_virtual_placement(&mut self, id: u32, placement: u32, cols: u32, rows: u32) {
        let seq = self.next_vp_seq();
        self.virtual_placements.insert(
            (id, placement),
            VirtualPlacement {
                id,
                placement,
                cols,
                rows,
                seq,
            },
        );
        if self.virtual_placements.len() > self.max_virtual_placements {
            // First drop orphaned virtual placements whose image is not cached
            // (preserving the one we just inserted, which may precede `a=t`).
            let stored = &self.stored;
            self.virtual_placements.retain(|&(vp_id, vp_p), _| {
                (vp_id == id && vp_p == placement) || stored.contains_key(&vp_id)
            });
            // If still over budget (e.g. many placements on live images), evict
            // oldest by monotonic insertion sequence.
            while self.virtual_placements.len() > self.max_virtual_placements {
                let Some((&evict_key, _)) = self
                    .virtual_placements
                    .iter()
                    .filter(|&(&k, _)| k != (id, placement))
                    .min_by_key(|(_, vp)| vp.seq)
                else {
                    break;
                };
                self.virtual_placements.remove(&evict_key);
            }
        }
    }

    fn enqueue_pending_direct_inner(
        &mut self,
        placement: ImagePlacement,
        anchor_row: i64,
        anchor_col: usize,
    ) {
        self.pending_direct.retain(|p| {
            !(p.placement.id == placement.id
                && p.placement.number == placement.number
                && p.placement.placement == placement.placement)
        });
        self.pending_direct.push(PendingDirectPlacement {
            placement,
            anchor_row,
            anchor_col,
        });
        let overflow = self.pending_direct.len().saturating_sub(MAX_PENDING_DIRECT);
        if overflow > 0 {
            self.pending_direct.drain(..overflow);
        }
    }

    fn has_any_placement_for(&self, id: u32) -> bool {
        let stored_number = self.stored.get(&id).map_or(0, |s| s.number);
        self.placed.iter().any(|p| p.id == id)
            || self
                .virtual_placements
                .keys()
                .any(|&(vp_id, _)| vp_id == id)
            || self.pending_direct.iter().any(|p| {
                p.placement.id == id
                    || (p.placement.id == 0
                        && stored_number != 0
                        && p.placement.number == stored_number)
            })
    }

    fn has_any_placement_for_number(&self, number: u32) -> bool {
        if number == 0 {
            return false;
        }
        let stored_ids: Vec<u32> = self
            .stored
            .values()
            .filter(|s| s.number == number)
            .map(|s| s.id)
            .collect();
        self.placed
            .iter()
            .any(|p| p.number == number || stored_ids.contains(&p.id))
            || self
                .virtual_placements
                .keys()
                .any(|&(vp_id, _)| stored_ids.contains(&vp_id))
            || self.pending_direct.iter().any(|p| {
                p.placement.number == number
                    || (p.placement.id != 0 && stored_ids.contains(&p.placement.id))
            })
    }

    fn retire_candidates(&mut self, candidates: Vec<(Arc<RenderImage>, Arc<AtomicBool>)>) {
        for (data, painted) in candidates {
            maybe_retire(
                &data,
                &painted,
                &self.stored,
                &self.placed,
                &mut self.retired,
            );
        }
    }

    fn evict_stored_lru(
        &mut self,
        keep_key: Option<u32>,
        removed: &mut Vec<(Arc<RenderImage>, Arc<AtomicBool>)>,
    ) {
        while self.stored.len() > MAX_STORED_IMAGES
            || (self.stored.len() > 1 && self.stored_bytes > self.max_stored_bytes)
        {
            let Some((&evict_key, _)) = self
                .stored
                .iter()
                .filter(|&(&k, _)| Some(k) != keep_key)
                .min_by_key(|(_, v)| v.last_used)
            else {
                break;
            };
            if let Some(evicted) = self.stored.remove(&evict_key) {
                self.stored_bytes = self.stored_bytes.saturating_sub(evicted.byte_size);
                self.virtual_placements
                    .retain(|&(id, _), _| id != evict_key);
                removed.push((evicted.data, evicted.painted));
            }
        }
    }
}

/// A pane's image store, shared between the reader/decode threads (writers) and
/// the paint path (reader).
#[derive(Clone, Default)]
pub struct ImageStore(Arc<Mutex<StoreInner>>);

impl ImageStore {
    pub fn new() -> Self {
        Self::default()
    }

    #[cfg(test)]
    fn with_stored_budget(max_stored_bytes: usize) -> Self {
        Self(Arc::new(Mutex::new(StoreInner {
            max_stored_bytes,
            ..StoreInner::default()
        })))
    }

    #[cfg(test)]
    fn with_virtual_placement_cap(max_virtual_placements: usize) -> Self {
        Self(Arc::new(Mutex::new(StoreInner {
            max_virtual_placements,
            ..StoreInner::default()
        })))
    }

    /// Place a freshly built direct placement at (`anchor_row`, `anchor_col`).
    /// A new placement with the same `(id, placement)` replaces the existing
    /// one in place; anonymous images (`id == 0`) always append. Replaced
    /// frames are retired for atlas eviction once no live reference remains.
    #[cfg_attr(not(test), allow(dead_code))]
    pub fn place(&self, img: PlacedImage) {
        let Ok(mut inner) = self.0.lock() else { return };
        let mut removed = Vec::new();
        inner.push_placed(img, &mut removed);
        inner.retire_candidates(removed);
    }

    /// Commit a freshly decoded [`PendingFrame`] into the store:
    /// - Addressable images (`id != 0` or `number != 0`) are stored in `stored`
    ///   (with bounded LRU eviction).
    /// - If `frame.img.display` (`a=T`), also creates a direct placement (`U=0`)
    ///   or virtual placement (`U=1`).
    /// - Any pending direct `a=p` placements waiting on this image are
    ///   materialized immediately.
    pub fn insert_image(&self, frame: PendingFrame, decoded: (Arc<RenderImage>, u32, u32)) {
        let Ok(mut inner) = self.0.lock() else { return };
        let (data, width_px, height_px) = decoded;
        let painted = Arc::new(AtomicBool::new(false));
        let byte_size = (width_px as usize)
            .saturating_mul(height_px as usize)
            .saturating_mul(4);
        let mut removed = Vec::new();

        let store_key = if frame.img.id != 0 {
            Some(frame.img.id)
        } else if frame.img.number != 0 {
            Some(inner.alloc_synthetic_id())
        } else {
            None
        };

        if let Some(key) = store_key {
            let clock = inner.next_clock();
            let created_seq = inner.next_created_seq();
            if let Some(old) = inner.stored.insert(
                key,
                StoredImage {
                    id: key,
                    number: frame.img.number,
                    data: data.clone(),
                    width_px,
                    height_px,
                    byte_size,
                    painted: painted.clone(),
                    created_seq,
                    last_used: clock,
                },
            ) {
                inner.stored_bytes = inner.stored_bytes.saturating_sub(old.byte_size);
                removed.push((old.data, old.painted));
            }
            inner.stored_bytes = inner.stored_bytes.saturating_add(byte_size);
        }

        if frame.img.display {
            if frame.img.unicode_placeholder {
                if let Some(key) = store_key {
                    inner.insert_virtual_placement(
                        key,
                        frame.img.placement,
                        frame.img.cols,
                        frame.img.rows,
                    );
                }
            } else {
                inner.push_placed(
                    PlacedImage {
                        data: data.clone(),
                        anchor_row: frame.anchor_row,
                        anchor_col: frame.anchor_col,
                        width_px,
                        height_px,
                        cols: frame.img.cols,
                        rows: frame.img.rows,
                        id: store_key.unwrap_or(0),
                        number: frame.img.number,
                        placement: frame.img.placement,
                        painted: painted.clone(),
                    },
                    &mut removed,
                );
            }
        }

        // Materialize any `a=p` (`U=0`) direct placements that arrived while
        // this image was still queued/decoding.
        if let Some(key) = store_key {
            let mut matched = Vec::new();
            let mut remaining = Vec::with_capacity(inner.pending_direct.len());
            for pending in inner.pending_direct.drain(..) {
                let id_match = pending.placement.id != 0 && pending.placement.id == frame.img.id;
                let num_match = pending.placement.id == 0
                    && pending.placement.number != 0
                    && pending.placement.number == frame.img.number;
                if id_match || num_match {
                    matched.push(pending);
                } else {
                    remaining.push(pending);
                }
            }
            inner.pending_direct = remaining;
            if !matched.is_empty() {
                let clock = inner.next_clock();
                if let Some(stored) = inner.stored.get_mut(&key) {
                    stored.last_used = clock;
                }
                for pending in matched {
                    inner.push_placed(
                        PlacedImage {
                            data: data.clone(),
                            anchor_row: pending.anchor_row,
                            anchor_col: pending.anchor_col,
                            width_px,
                            height_px,
                            cols: pending.placement.cols,
                            rows: pending.placement.rows,
                            id: key,
                            number: frame.img.number,
                            placement: pending.placement.placement,
                            painted: painted.clone(),
                        },
                        &mut removed,
                    );
                }
            }
        }

        inner.evict_stored_lru(store_key, &mut removed);
        inner.retire_candidates(removed);
    }

    fn enqueue_pending_direct(
        &self,
        placement: ImagePlacement,
        anchor_row: i64,
        anchor_col: usize,
    ) {
        if let Ok(mut inner) = self.0.lock() {
            inner.enqueue_pending_direct_inner(placement, anchor_row, anchor_col);
        }
    }

    fn clear_pending_direct_for(&self, id: u32, number: u32) {
        if id == 0 && number == 0 {
            return;
        }
        if let Ok(mut inner) = self.0.lock() {
            inner.pending_direct.retain(|p| {
                let id_match = id != 0 && p.placement.id == id;
                let num_match = number != 0 && p.placement.id == 0 && p.placement.number == number;
                !(id_match || num_match)
            });
        }
    }

    fn has_any_placement_for_id(&self, id: u32) -> bool {
        self.0
            .lock()
            .map(|inner| inner.has_any_placement_for(id))
            .unwrap_or(false)
    }

    fn has_any_placement_for_number(&self, number: u32) -> bool {
        self.0
            .lock()
            .map(|inner| inner.has_any_placement_for_number(number))
            .unwrap_or(false)
    }

    /// Apply an `a=p` placement command.
    ///
    /// - `U=1` registers (or updates) a [`VirtualPlacement`] immediately, even
    ///   if the image's `a=t` is still decoding; once decoding finishes and
    ///   wakes the view, the placeholder paint path picks up both.
    /// - `U=0` creates a direct [`PlacedImage`] from the cached [`StoredImage`]
    ///   at `(anchor_row, anchor_col)`, or buffers it in `pending_direct` if
    ///   the image has not finished decoding yet.
    ///
    /// Returns `true` when the visible placement state changed and a repaint is
    /// warranted.
    pub fn place_from_command(
        &self,
        placement: ImagePlacement,
        anchor_row: i64,
        anchor_col: usize,
    ) -> bool {
        let Ok(mut inner) = self.0.lock() else {
            return false;
        };

        if placement.unicode_placeholder {
            let effective_id = if placement.id != 0 {
                placement.id
            } else {
                match inner.find_stored_key(0, placement.number) {
                    Some(id) => id,
                    None => return false,
                }
            };
            let clock = inner.next_clock();
            if let Some(stored) = inner.stored.get_mut(&effective_id) {
                stored.last_used = clock;
            }
            inner.insert_virtual_placement(
                effective_id,
                placement.placement,
                placement.cols,
                placement.rows,
            );
            return true;
        }

        let Some(key) = inner.find_stored_key(placement.id, placement.number) else {
            // Image is not in `stored` yet (e.g. `a=t` is still decoding on
            // `DecodeWorker`). Remember this placement so `insert_image` can
            // materialize it as soon as decode finishes.
            inner.enqueue_pending_direct_inner(placement, anchor_row, anchor_col);
            return false;
        };

        let clock = inner.next_clock();
        let (data, number, width_px, height_px, painted) = {
            let stored = inner.stored.get_mut(&key).unwrap();
            stored.last_used = clock;
            (
                stored.data.clone(),
                stored.number,
                stored.width_px,
                stored.height_px,
                stored.painted.clone(),
            )
        };
        let mut removed = Vec::new();
        inner.push_placed(
            PlacedImage {
                data,
                anchor_row,
                anchor_col,
                width_px,
                height_px,
                cols: placement.cols,
                rows: placement.rows,
                id: key,
                number,
                placement: placement.placement,
                painted,
            },
            &mut removed,
        );
        inner.retire_candidates(removed);
        true
    }

    /// Apply a delete selector with full Kitty lowercase/uppercase semantics:
    /// - `d=a`: delete all visible placements (`placed`, `virtual_placements`,
    ///   `pending_direct`), **keep `stored`**.
    /// - `d=A`: delete all visible placements AND free all `stored` images.
    /// - `d=i`: delete matching placements (`del.id != 0 && id == del.id` and,
    ///   when `del.placement != 0`, `placement == del.placement`), **keep
    ///   `stored`**.
    /// - `d=I`: same placement deletion as `d=i`; also free `stored[del.id]`
    ///   when `del.placement == 0` or no placements remain for `del.id`.
    /// - `d=n` / `d=N`: same as `d=i` / `d=I` but matching `number == del.number`
    ///   (guarded by `del.number != 0`).
    /// - `d=p` / `d=P`: delete placements matching `del.placement != 0 &&
    ///   placement == del.placement` (scoped to `del.id` when non-zero); for
    ///   `d=P`, also free any affected `stored` image with no remaining
    ///   placements.
    pub fn delete(&self, del: &ImageDelete) {
        let Ok(mut inner) = self.0.lock() else { return };
        let mut removed = Vec::new();
        match del.target {
            b'a' => {
                for p in inner.placed.drain(..) {
                    removed.push((p.data, p.painted));
                }
                inner.virtual_placements.clear();
                inner.pending_direct.clear();
            }
            b'A' => {
                for p in inner.placed.drain(..) {
                    removed.push((p.data, p.painted));
                }
                inner.virtual_placements.clear();
                inner.pending_direct.clear();
                for (_, s) in inner.stored.drain() {
                    removed.push((s.data, s.painted));
                }
                inner.stored_bytes = 0;
            }
            b'i' | b'I' if del.id != 0 => {
                let matches = |id: u32, p: u32| -> bool {
                    id == del.id && (del.placement == 0 || p == del.placement)
                };
                inner.placed.retain(|p| {
                    let drop_it = matches(p.id, p.placement);
                    if drop_it {
                        removed.push((p.data.clone(), p.painted.clone()));
                    }
                    !drop_it
                });
                inner
                    .virtual_placements
                    .retain(|&(id, p), _| !matches(id, p));
                inner
                    .pending_direct
                    .retain(|p| !matches(p.placement.id, p.placement.placement));
                if del.target == b'I'
                    && (del.placement == 0 || !inner.has_any_placement_for(del.id))
                    && let Some(s) = inner.stored.remove(&del.id)
                {
                    inner.stored_bytes = inner.stored_bytes.saturating_sub(s.byte_size);
                    removed.push((s.data, s.painted));
                }
            }
            b'n' | b'N' if del.number != 0 => {
                let stored_ids: Vec<u32> = inner
                    .stored
                    .values()
                    .filter(|s| s.number == del.number)
                    .map(|s| s.id)
                    .collect();
                inner.placed.retain(|p| {
                    let id_or_num = p.number == del.number || stored_ids.contains(&p.id);
                    let drop_it = id_or_num && (del.placement == 0 || p.placement == del.placement);
                    if drop_it {
                        removed.push((p.data.clone(), p.painted.clone()));
                    }
                    !drop_it
                });
                inner.virtual_placements.retain(|&(id, p), _| {
                    let drop_it =
                        stored_ids.contains(&id) && (del.placement == 0 || p == del.placement);
                    !drop_it
                });
                inner.pending_direct.retain(|p| {
                    let id_or_num = p.placement.number == del.number
                        || (p.placement.id != 0 && stored_ids.contains(&p.placement.id));
                    let drop_it =
                        id_or_num && (del.placement == 0 || p.placement.placement == del.placement);
                    !drop_it
                });
                if del.target == b'N' {
                    for id in stored_ids {
                        if (del.placement == 0 || !inner.has_any_placement_for(id))
                            && let Some(s) = inner.stored.remove(&id)
                        {
                            inner.stored_bytes = inner.stored_bytes.saturating_sub(s.byte_size);
                            removed.push((s.data, s.painted));
                        }
                    }
                }
            }
            b'p' | b'P' if del.placement != 0 => {
                let matches = |id: u32, p: u32| -> bool {
                    p == del.placement && (del.id == 0 || id == del.id)
                };
                let mut affected_ids: Vec<u32> = Vec::new();
                if del.id != 0 {
                    affected_ids.push(del.id);
                }
                inner.placed.retain(|p| {
                    let drop_it = matches(p.id, p.placement);
                    if drop_it {
                        if p.id != 0 && !affected_ids.contains(&p.id) {
                            affected_ids.push(p.id);
                        }
                        removed.push((p.data.clone(), p.painted.clone()));
                    }
                    !drop_it
                });
                inner.virtual_placements.retain(|&(id, p), _| {
                    let drop_it = matches(id, p);
                    if drop_it && id != 0 && !affected_ids.contains(&id) {
                        affected_ids.push(id);
                    }
                    !drop_it
                });
                inner.pending_direct.retain(|p| {
                    let drop_it = matches(p.placement.id, p.placement.placement);
                    if drop_it && p.placement.id != 0 && !affected_ids.contains(&p.placement.id) {
                        affected_ids.push(p.placement.id);
                    }
                    !drop_it
                });
                if del.target == b'P' {
                    for id in affected_ids {
                        if !inner.has_any_placement_for(id)
                            && let Some(s) = inner.stored.remove(&id)
                        {
                            inner.stored_bytes = inner.stored_bytes.saturating_sub(s.byte_size);
                            removed.push((s.data, s.painted));
                        }
                    }
                }
            }
            // A selector we don't model (or a guarded 0 id/number/placement):
            // leave the store untouched.
            _ => {}
        }
        inner.retire_candidates(removed);
    }

    /// Drain retired atlas images and snapshot direct placements in one lock
    /// acquisition without cloning the `stored` / `virtual_placements` maps.
    ///
    /// Draining `retired` inside the same lock *before* any subsequent
    /// [`claim_placeholder_if`](Self::claim_placeholder_if) preserves the
    /// ordering invariant: an image still live in `stored` or `placed` can
    /// never be in the returned `retired` list, so `window.drop_image` at the
    /// end of paint never evicts an image this frame just painted.
    ///
    /// Zero allocations when `retired` and `placed` are empty — even if
    /// `stored` holds hundreds of cached images.
    pub fn take_paint_state(&self) -> (Vec<Arc<RenderImage>>, Vec<PlacedImage>) {
        self.0
            .lock()
            .map(|mut s| {
                let retired = std::mem::take(&mut s.retired);
                let placed = if s.placed.is_empty() {
                    Vec::new()
                } else {
                    s.placed.clone()
                };
                (retired, placed)
            })
            .unwrap_or_default()
    }

    /// Look up one visible Unicode placeholder run in O(1), compute its layout
    /// via `layout`, and atomically claim the stored image for paint under the
    /// same lock — avoiding per-frame `HashMap` clones.
    pub fn claim_placeholder_if<T>(
        &self,
        image_id: u32,
        placement_id: u32,
        layout: impl FnOnce(&StoredImage, VirtualPlacement) -> Option<T>,
    ) -> Option<(Arc<RenderImage>, T)> {
        let inner = self.0.lock().ok()?;
        let stored = inner.stored.get(&image_id)?;
        let vp = *find_virtual_placement(&inner.virtual_placements, image_id, placement_id)?;
        let computed = layout(stored, vp)?;
        stored.painted.store(true, Ordering::Release);
        Some((stored.data.clone(), computed))
    }

    /// Snapshot the placed images, cached image metadata, and virtual
    /// placements (test helper).
    #[cfg(test)]
    pub fn snapshot(&self) -> ImageSnapshot {
        self.0
            .lock()
            .map(|s| ImageSnapshot {
                placed: if s.placed.is_empty() {
                    Vec::new()
                } else {
                    s.placed.clone()
                },
                stored: if s.stored.is_empty() {
                    HashMap::new()
                } else {
                    s.stored.clone()
                },
                virtual_placements: if s.virtual_placements.is_empty() {
                    HashMap::new()
                } else {
                    s.virtual_placements.clone()
                },
            })
            .unwrap_or_default()
    }

    /// Claim one still-current direct placement immediately before painting it.
    ///
    /// The store lock closes the race with replacement: once this returns true,
    /// a replacing frame must retire the old atlas image once all live
    /// references are gone. If the snapshot is already stale, it is not painted
    /// and needs no later atlas cleanup.
    pub fn claim_for_paint(&self, image: &PlacedImage) -> bool {
        self.0
            .lock()
            .map(|inner| {
                let current = inner
                    .placed
                    .iter()
                    .any(|placed| Arc::ptr_eq(&placed.data, &image.data));
                if current {
                    image.painted.store(true, Ordering::Release);
                }
                current
            })
            .unwrap_or(false)
    }

    /// Claim one still-current cached image immediately before painting it via
    /// Unicode placeholders (test helper).
    #[cfg(test)]
    pub fn claim_stored_for_paint(&self, image: &StoredImage) -> bool {
        self.0
            .lock()
            .map(|inner| {
                let current = inner
                    .stored
                    .get(&image.id)
                    .is_some_and(|stored| Arc::ptr_eq(&stored.data, &image.data));
                if current {
                    image.painted.store(true, Ordering::Release);
                }
                current
            })
            .unwrap_or(false)
    }

    /// Take the render images retired since the last call, for the paint path to
    /// evict from the sprite atlas (`Window::drop_image`). Draining here — the
    /// one place with `&mut Window` — is what stops a 60fps re-transmitting
    /// sender from leaking a GPU tile per frame and dragging the compositor down.
    #[cfg(test)]
    pub fn take_retired(&self) -> Vec<Arc<RenderImage>> {
        self.0
            .lock()
            .map(|mut s| std::mem::take(&mut s.retired))
            .unwrap_or_default()
    }

    /// Drain every image that may have an atlas allocation when its pane is
    /// released. The caller must stop the decode worker first so no new frame
    /// can land after this drain.
    pub fn take_for_release(&self) -> Vec<Arc<RenderImage>> {
        self.0
            .lock()
            .map(|mut inner| {
                let mut images = std::mem::take(&mut inner.retired);
                let mut push_unique = |data: Arc<RenderImage>, painted: &AtomicBool| {
                    if painted.load(Ordering::Acquire)
                        && !images.iter().any(|existing| Arc::ptr_eq(existing, &data))
                    {
                        images.push(data);
                    }
                };
                for placed in inner.placed.drain(..) {
                    push_unique(placed.data, &placed.painted);
                }
                for (_, stored) in inner.stored.drain() {
                    push_unique(stored.data, &stored.painted);
                }
                inner.stored_bytes = 0;
                inner.virtual_placements.clear();
                inner.pending_direct.clear();
                images
            })
            .unwrap_or_default()
    }

    /// Drop everything (the grid was cleared, so every anchor is meaningless).
    /// Painted frames are retired so their atlas tiles are still evicted.
    pub fn clear(&self) {
        if let Ok(mut inner) = self.0.lock() {
            let mut removed = Vec::new();
            for p in inner.placed.drain(..) {
                removed.push((p.data, p.painted));
            }
            for (_, s) in inner.stored.drain() {
                removed.push((s.data, s.painted));
            }
            inner.stored_bytes = 0;
            inner.virtual_placements.clear();
            inner.pending_direct.clear();
            inner.retire_candidates(removed);
        }
    }
}

/// Push `data` to `retired` only if it was actually painted to the GPU atlas,
/// no live reference remains in `stored` or `placed`, and it is not already
/// queued for retirement.
fn maybe_retire(
    data: &Arc<RenderImage>,
    painted: &AtomicBool,
    stored: &HashMap<u32, StoredImage>,
    placed: &[PlacedImage],
    retired: &mut Vec<Arc<RenderImage>>,
) {
    if !painted.load(Ordering::Acquire) {
        return;
    }
    if stored.values().any(|s| Arc::ptr_eq(&s.data, data))
        || placed.iter().any(|p| Arc::ptr_eq(&p.data, data))
        || retired.iter().any(|r| Arc::ptr_eq(r, data))
    {
        return;
    }
    retired.push(data.clone());
}

/// A raw (still-compressed) image frame handed to the [`DecodeWorker`], with the
/// grid anchor the reader captured the instant the transmission arrived. Keeping
/// the anchor with the frame lets decoding move off the reader thread without
/// losing the cursor position the image was drawn at.
pub struct PendingFrame {
    pub img: Image,
    pub anchor_row: i64,
    pub anchor_col: usize,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
struct FrameIdentity {
    id: u32,
    placement: u32,
}

impl FrameIdentity {
    fn of(img: &Image) -> Self {
        Self {
            id: img.id,
            placement: img.placement,
        }
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum FrameDeleteAction {
    Keep,
    SuppressDisplay,
    Cancel,
}

fn classify_frame_delete(
    identity: FrameIdentity,
    number: u32,
    display: bool,
    has_address: bool,
    keep_stored_data: bool,
    del: &ImageDelete,
) -> FrameDeleteAction {
    match del.target {
        b'A' => FrameDeleteAction::Cancel,
        b'a' => {
            if !display {
                FrameDeleteAction::Keep
            } else if has_address {
                FrameDeleteAction::SuppressDisplay
            } else {
                FrameDeleteAction::Cancel
            }
        }
        b'i' if del.id != 0 => {
            let matches = identity.id == del.id
                && (del.placement == 0 || identity.placement == del.placement);
            if !matches || !display {
                FrameDeleteAction::Keep
            } else if has_address {
                FrameDeleteAction::SuppressDisplay
            } else {
                FrameDeleteAction::Cancel
            }
        }
        b'I' if del.id != 0 => {
            let matches = identity.id == del.id
                && (del.placement == 0 || identity.placement == del.placement);
            if !matches {
                FrameDeleteAction::Keep
            } else if del.placement != 0 && keep_stored_data {
                if display {
                    FrameDeleteAction::SuppressDisplay
                } else {
                    FrameDeleteAction::Keep
                }
            } else {
                FrameDeleteAction::Cancel
            }
        }
        b'n' if del.number != 0 => {
            let matches =
                number == del.number && (del.placement == 0 || identity.placement == del.placement);
            if !matches || !display {
                FrameDeleteAction::Keep
            } else if has_address {
                FrameDeleteAction::SuppressDisplay
            } else {
                FrameDeleteAction::Cancel
            }
        }
        b'N' if del.number != 0 => {
            let matches =
                number == del.number && (del.placement == 0 || identity.placement == del.placement);
            if !matches {
                FrameDeleteAction::Keep
            } else if del.placement != 0 && keep_stored_data {
                if display {
                    FrameDeleteAction::SuppressDisplay
                } else {
                    FrameDeleteAction::Keep
                }
            } else {
                FrameDeleteAction::Cancel
            }
        }
        b'p' if del.placement != 0 => {
            let matches =
                identity.placement == del.placement && (del.id == 0 || identity.id == del.id);
            if !matches || !display {
                FrameDeleteAction::Keep
            } else if has_address {
                FrameDeleteAction::SuppressDisplay
            } else {
                FrameDeleteAction::Cancel
            }
        }
        b'P' if del.placement != 0 => {
            let matches =
                identity.placement == del.placement && (del.id == 0 || identity.id == del.id);
            if matches {
                FrameDeleteAction::Cancel
            } else {
                FrameDeleteAction::Keep
            }
        }
        _ => FrameDeleteAction::Keep,
    }
}

fn upload_matches_placement(frame_id: u32, frame_number: u32, placement: &ImagePlacement) -> bool {
    if placement.id != 0 {
        frame_id == placement.id
    } else if placement.number != 0 {
        frame_number == placement.number
    } else {
        false
    }
}

struct QueuedFrame {
    frame: PendingFrame,
    identity: FrameIdentity,
    replaceable: bool,
    sequence: u64,
}

#[derive(Clone, Copy, Debug)]
struct InFlight {
    sequence: u64,
    identity: FrameIdentity,
    number: u32,
    display: bool,
    has_address: bool,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum InFlightAction {
    SuppressDisplay,
    Cancel,
}

#[derive(Default)]
struct InboxState {
    pending: VecDeque<QueuedFrame>,
    pending_bytes: usize,
    latest: Vec<(FrameIdentity, u64)>,
    in_flight: Option<InFlight>,
    in_flight_action: Option<(u64, InFlightAction)>,
    next_sequence: u64,
    closed: bool,
}

struct DecodeInbox {
    state: Mutex<InboxState>,
    ready: Condvar,
}

/// Cap on distinct queued undecoded frames. Sized to absorb bursts of small
/// inline PNGs (e.g. rendered Markdown equations) without dropping them, while
/// large raw browser frames remain bounded by [`MAX_PENDING_BYTES`] and
/// coalesced by `(id, placement)`.
const MAX_PENDING_FRAMES: usize = 64;
const MAX_PENDING_BYTES: usize = tty7_core::core::kitty_graphics::MAX_IMAGE_BYTES;

impl DecodeInbox {
    fn new() -> Self {
        Self {
            state: Mutex::new(InboxState::default()),
            ready: Condvar::new(),
        }
    }

    fn submit(&self, frame: PendingFrame) {
        let Ok(mut state) = self.state.lock() else {
            return;
        };
        if state.closed {
            return;
        }

        state.next_sequence = state.next_sequence.wrapping_add(1);
        let sequence = state.next_sequence;
        let identity = FrameIdentity::of(&frame.img);
        let replaceable = frame.img.id != 0;
        if replaceable {
            if let Some(index) = state
                .pending
                .iter()
                .position(|queued| queued.replaceable && queued.identity == identity)
                && let Some(old) = state.pending.remove(index)
            {
                state.pending_bytes = state.pending_bytes.saturating_sub(old.frame.img.data.len());
            }
            if let Some((_, latest)) = state
                .latest
                .iter_mut()
                .find(|(candidate, _)| *candidate == identity)
            {
                *latest = sequence;
            } else {
                state.latest.push((identity, sequence));
            }
        }

        state.pending_bytes = state.pending_bytes.saturating_add(frame.img.data.len());
        state.pending.push_back(QueuedFrame {
            frame,
            identity,
            replaceable,
            sequence,
        });
        while state.pending.len() > MAX_PENDING_FRAMES
            || (state.pending.len() > 1 && state.pending_bytes > MAX_PENDING_BYTES)
        {
            if let Some(old) = state.pending.pop_front() {
                state.pending_bytes = state.pending_bytes.saturating_sub(old.frame.img.data.len());
                remove_latest_if(
                    &mut state.latest,
                    old.replaceable.then_some(old.identity),
                    old.sequence,
                );
            }
        }
        drop(state);
        self.ready.notify_one();
    }

    /// Place an `a=p` command while keeping strict `inbox.state -> store.0`
    /// lock ordering. If a newer upload for the same image is still queued or
    /// decoding in `inbox`, a direct (`U=0`) placement waits in `pending_direct`
    /// instead of binding to stale cached pixels.
    fn place(
        &self,
        placement: ImagePlacement,
        anchor_row: i64,
        anchor_col: usize,
        store: &ImageStore,
    ) -> bool {
        let Ok(state) = self.state.lock() else {
            return false;
        };
        if !placement.unicode_placeholder {
            let in_flight_match = state.in_flight.is_some_and(|inf| {
                state.in_flight_action != Some((inf.sequence, InFlightAction::Cancel))
                    && upload_matches_placement(inf.identity.id, inf.number, &placement)
            });
            let pending_match = state.pending.iter().any(|queued| {
                upload_matches_placement(queued.identity.id, queued.frame.img.number, &placement)
            });
            if in_flight_match || pending_match {
                store.enqueue_pending_direct(placement, anchor_row, anchor_col);
                return false;
            }
        }
        store.place_from_command(placement, anchor_row, anchor_col)
    }

    fn delete(&self, del: &ImageDelete, store: &ImageStore) {
        let Ok(mut state) = self.state.lock() else {
            return;
        };
        // Apply to `store` first (strict `inbox.state -> store.0` lock order)
        // so placement-scoped `d=I` / `d=N` can tell whether another active
        // placement still needs the stored image data.
        store.delete(del);
        let keep_stored_data = match del.target {
            b'I' if del.id != 0 && del.placement != 0 => {
                store.has_any_placement_for_id(del.id)
                    || state.pending.iter().any(|q| {
                        q.identity.id == del.id
                            && q.frame.img.display
                            && q.identity.placement != del.placement
                    })
            }
            b'N' if del.number != 0 && del.placement != 0 => {
                store.has_any_placement_for_number(del.number)
                    || state.pending.iter().any(|q| {
                        q.frame.img.number == del.number
                            && q.frame.img.display
                            && q.identity.placement != del.placement
                    })
            }
            _ => false,
        };
        if let Some(in_flight) = state.in_flight {
            match classify_frame_delete(
                in_flight.identity,
                in_flight.number,
                in_flight.display,
                in_flight.has_address,
                keep_stored_data,
                del,
            ) {
                FrameDeleteAction::Cancel => {
                    state.in_flight_action = Some((in_flight.sequence, InFlightAction::Cancel));
                    remove_latest_if(
                        &mut state.latest,
                        (in_flight.identity.id != 0).then_some(in_flight.identity),
                        in_flight.sequence,
                    );
                }
                FrameDeleteAction::SuppressDisplay => {
                    // Never downgrade an existing Cancel for the same sequence.
                    if state.in_flight_action != Some((in_flight.sequence, InFlightAction::Cancel))
                    {
                        state.in_flight_action =
                            Some((in_flight.sequence, InFlightAction::SuppressDisplay));
                    }
                }
                FrameDeleteAction::Keep => {}
            }
        }
        let mut kept = VecDeque::with_capacity(state.pending.len());
        while let Some(mut queued) = state.pending.pop_front() {
            let has_address = queued.frame.img.id != 0 || queued.frame.img.number != 0;
            match classify_frame_delete(
                queued.identity,
                queued.frame.img.number,
                queued.frame.img.display,
                has_address,
                keep_stored_data,
                del,
            ) {
                FrameDeleteAction::Cancel => {
                    state.pending_bytes = state
                        .pending_bytes
                        .saturating_sub(queued.frame.img.data.len());
                    remove_latest_if(
                        &mut state.latest,
                        queued.replaceable.then_some(queued.identity),
                        queued.sequence,
                    );
                }
                FrameDeleteAction::SuppressDisplay => {
                    queued.frame.img.display = false;
                    kept.push_back(queued);
                }
                FrameDeleteAction::Keep => {
                    kept.push_back(queued);
                }
            }
        }
        state.pending = kept;
    }

    fn recv(&self) -> Option<QueuedFrame> {
        let mut state = self.state.lock().ok()?;
        while state.pending.is_empty() && !state.closed {
            state = self.ready.wait(state).ok()?;
        }
        let queued = state.pending.pop_front()?;
        state.pending_bytes = state
            .pending_bytes
            .saturating_sub(queued.frame.img.data.len());
        state.in_flight = Some(InFlight {
            sequence: queued.sequence,
            identity: queued.identity,
            number: queued.frame.img.number,
            display: queued.frame.img.display,
            has_address: queued.frame.img.id != 0 || queued.frame.img.number != 0,
        });
        Some(queued)
    }

    fn place_if_current(
        &self,
        mut queued: QueuedFrame,
        decoded: (Arc<RenderImage>, u32, u32),
        store: &ImageStore,
    ) -> bool {
        let Ok(mut state) = self.state.lock() else {
            return false;
        };
        state.in_flight = None;
        if let Some((seq, action)) = state.in_flight_action
            && seq == queued.sequence
        {
            state.in_flight_action = None;
            match action {
                InFlightAction::Cancel => {
                    remove_latest_if(
                        &mut state.latest,
                        queued.replaceable.then_some(queued.identity),
                        queued.sequence,
                    );
                    return false;
                }
                InFlightAction::SuppressDisplay => {
                    queued.frame.img.display = false;
                }
            }
        }
        if queued.replaceable
            && !state.latest.iter().any(|(identity, sequence)| {
                *identity == queued.identity && *sequence == queued.sequence
            })
        {
            return false;
        }

        remove_latest_if(
            &mut state.latest,
            queued.replaceable.then_some(queued.identity),
            queued.sequence,
        );
        store.insert_image(queued.frame, decoded);
        true
    }

    fn discard(&self, queued: QueuedFrame, store: &ImageStore) {
        if let Ok(mut state) = self.state.lock() {
            state.in_flight = None;
            if state
                .in_flight_action
                .is_some_and(|(seq, _)| seq == queued.sequence)
            {
                state.in_flight_action = None;
            }
            remove_latest_if(
                &mut state.latest,
                queued.replaceable.then_some(queued.identity),
                queued.sequence,
            );
            let clear_id = if queued.identity.id != 0
                && !state
                    .pending
                    .iter()
                    .any(|q| q.identity.id == queued.identity.id)
            {
                queued.identity.id
            } else {
                0
            };
            let clear_number = if queued.frame.img.number != 0
                && !state
                    .pending
                    .iter()
                    .any(|q| q.frame.img.number == queued.frame.img.number)
            {
                queued.frame.img.number
            } else {
                0
            };
            if clear_id != 0 || clear_number != 0 {
                store.clear_pending_direct_for(clear_id, clear_number);
            }
        }
    }

    fn close(&self) {
        if let Ok(mut state) = self.state.lock() {
            state.closed = true;
        }
        self.ready.notify_one();
    }

    #[cfg(test)]
    fn pending_frames(&self) -> usize {
        self.state
            .lock()
            .map(|state| state.pending.len())
            .unwrap_or(0)
    }
}

fn remove_latest_if(
    latest: &mut Vec<(FrameIdentity, u64)>,
    key: Option<FrameIdentity>,
    sequence: u64,
) {
    if let Some(key) = key {
        latest.retain(|(candidate, current)| *candidate != key || *current != sequence);
    }
}

/// Off-thread image decoder with newest-frame-wins coalescing — the crux of the
/// performance story (issue #213).
///
/// A full-window browser frame is ~28 MB of RGBA after zlib inflate, and the
/// inflate alone measures ~42 ms. Doing that inline on the reader thread (which
/// also services PTY output and scrolling) blocks the whole pane for ~42 ms per
/// frame, and a 60fps sender queues frames faster than they drain — latency
/// grows without bound and scrolling stutters. This is the cost the
/// device-pixel resolution bump quadrupled.
///
/// The fix mirrors how kitty/ghostty stay smooth: decode off the I/O thread, and
/// when the producer outruns the decoder, **drop stale frames instead of
/// queuing them**. A bounded [`inbox`] of one *replaceable slot per image id*
/// means a re-transmitting browser only ever has its latest frame per image
/// waiting; older undecoded frames are discarded before they cost an inflate.
/// The worker decodes the newest, commits it to `store`, and wakes the view.
///
/// [`inbox`]: DecodeWorker::inbox
pub struct DecodeWorker {
    inbox: Arc<DecodeInbox>,
    store: ImageStore,
    handle: Option<JoinHandle<()>>,
}

impl DecodeWorker {
    /// Spawn the decode thread. `store` is the shared image store the worker
    /// writes decoded frames into; `wake` is called after each successful decode
    /// so the view repaints (a cloned `EventProxy::send_event(Wakeup)` in
    /// practice). The thread ends after the returned worker closes and drains
    /// its bounded inbox.
    pub fn spawn(store: ImageStore, wake: impl Fn() + Send + 'static) -> Self {
        Self::spawn_with_decoder(store, wake, decode)
    }

    fn spawn_with_decoder(
        store: ImageStore,
        wake: impl Fn() + Send + 'static,
        decoder: impl Fn(&mut Image) -> Option<(Arc<RenderImage>, u32, u32)> + Send + 'static,
    ) -> Self {
        let inbox = Arc::new(DecodeInbox::new());
        let worker_inbox = inbox.clone();
        let worker_store = store.clone();
        let handle = std::thread::Builder::new()
            .name("tty7-image-decode".to_string())
            .spawn(move || Self::run(worker_inbox, worker_store, wake, decoder))
            .ok();
        Self {
            inbox,
            store,
            handle,
        }
    }

    /// Hand a raw frame to the worker. Never blocks the caller (the reader
    /// thread): the frame is queued and decoded asynchronously. If the worker
    /// has gone away the frame is silently dropped — the pane is tearing down.
    pub fn submit(&self, frame: PendingFrame) {
        self.inbox.submit(frame);
    }

    /// Apply an `a=p` placement command. Returns `true` if visible placement
    /// state changed immediately.
    pub fn place(&self, placement: ImagePlacement, anchor_row: i64, anchor_col: usize) -> bool {
        self.inbox
            .place(placement, anchor_row, anchor_col, &self.store)
    }

    pub fn delete(&self, del: &ImageDelete) {
        self.inbox.delete(del, &self.store);
    }

    /// The decode loop blocks for the next already-coalesced frame. Replacement
    /// happens synchronously in `submit`, before a large payload can accumulate
    /// behind a slow inflate.
    fn run(
        inbox: Arc<DecodeInbox>,
        store: ImageStore,
        wake: impl Fn(),
        decoder: impl Fn(&mut Image) -> Option<(Arc<RenderImage>, u32, u32)>,
    ) {
        while let Some(mut queued) = inbox.recv() {
            match decoder(&mut queued.frame.img) {
                Some(decoded) => {
                    if inbox.place_if_current(queued, decoded, &store) {
                        wake();
                    }
                }
                None => inbox.discard(queued, &store),
            }
        }
    }

    #[cfg(test)]
    fn pending_frames(&self) -> usize {
        self.inbox.pending_frames()
    }
}

impl Drop for DecodeWorker {
    fn drop(&mut self) {
        self.inbox.close();
        if let Some(h) = self.handle.take() {
            let _ = h.join();
        }
    }
}

/// Decode a daemon [`Image`] frame into GPUI-ready pixels: inflate + expand to
/// RGBA (via the protocol type's own [`Image::take_rgba8`]), or decode a PNG
/// payload, then swap R↔B to the BGRA the sprite atlas wants. Returns the render
/// image and its true pixel dimensions (a PNG carries its own, overriding any
/// `s=`/`v=` the sender may have omitted). `None` if the payload can't be decoded.
///
/// Takes the [`Image`] by `&mut` so the uncompressed path can *move* its pixel
/// buffer straight into the render image (via [`Image::take_rgba8`]) rather than
/// cloning ~26 MiB per frame — the client hot path for a re-transmitting browser.
/// Only the pixel buffer is consumed; the image's placement metadata is left
/// intact for the caller.
pub fn decode(img: &mut Image) -> Option<(Arc<RenderImage>, u32, u32)> {
    let (src_w, src_h) = (img.width, img.height);
    let (mut rgba, w, h) = match img.format {
        WireFormat::Png => {
            // The one path pixels stay encoded through: decode with the `image`
            // crate (a direct dep, same version gpui uses) rather than the
            // protocol type, which declines PNG on purpose.
            let dyn_img = image::load_from_memory(&img.data).ok()?;
            let buf = dyn_img.into_rgba8();
            let (w, h) = buf.dimensions();
            (buf.into_raw(), w, h)
        }
        WireFormat::Rgb | WireFormat::Rgba => {
            let rgba = img.take_rgba8()?;
            (rgba, src_w, src_h)
        }
    };
    if w == 0 || h == 0 || rgba.len() < (w as usize * h as usize * 4) {
        return None;
    }
    rgba.truncate(w as usize * h as usize * 4);
    // RGBA → BGRA for the atlas. A channel swap and nothing else: `RenderImage`
    // holds *straight* alpha, not premultiplied. gpui's own producers say so —
    // `swap_rgba_pa_to_bgra`, which both the CoreGraphics text rasterizer and
    // the SVG renderer run their premultiplied output through, divides the
    // color channels back out by alpha on the way in. Premultiplying here would
    // darken every translucent pixel of an `f=100` PNG twice over.
    for px in rgba.as_chunks_mut::<4>().0 {
        px.swap(0, 2);
    }
    let buffer = RgbaImage::from_raw(w, h, rgba)?;
    let render = RenderImage::new(SmallVec::from_elem(Frame::new(buffer), 1));
    Some((Arc::new(render), w, h))
}

#[cfg(test)]
mod tests {
    use super::*;

    /// A raw 1x1 opaque-red RGBA image, the minimum a placement needs, built the
    /// way the daemon delivers one (base64-decoded, uncompressed).
    fn red_pixel() -> Image {
        Image {
            id: 0,
            number: 0,
            placement: 0,
            width: 1,
            height: 1,
            cols: 0,
            rows: 0,
            data: vec![0xff, 0x00, 0x00, 0xff],
            format: WireFormat::Rgba,
            compressed: false,
            display: true,
            unicode_placeholder: false,
        }
    }

    fn del(target: u8, id: u32, placement: u32) -> ImageDelete {
        ImageDelete {
            target,
            id,
            number: 0,
            placement,
        }
    }

    fn placed(id: u32, placement: u32) -> PlacedImage {
        let (data, w, h) = decode(&mut red_pixel()).unwrap();
        PlacedImage {
            data,
            anchor_row: 0,
            anchor_col: 0,
            width_px: w,
            height_px: h,
            cols: 0,
            rows: 0,
            id,
            number: 0,
            placement,
            painted: Arc::new(AtomicBool::new(false)),
        }
    }

    #[test]
    fn decodes_rgba_and_swaps_to_bgra() {
        let mut img = Image {
            data: vec![1, 2, 3, 4],
            ..red_pixel()
        };
        let (data, w, h) = decode(&mut img).unwrap();
        assert_eq!((w, h), (1, 1));
        // Red/blue swapped: RGBA [1,2,3,4] → BGRA [3,2,1,4].
        assert_eq!(data.as_bytes(0).unwrap(), &[3, 2, 1, 4]);
    }

    #[test]
    fn same_id_replaces_in_place() {
        let store = ImageStore::new();
        store.place(placed(7, 1));
        store.place(placed(7, 1));
        assert_eq!(
            store.snapshot().placed.len(),
            1,
            "a re-transmit replaces, not stacks"
        );
    }

    #[test]
    fn anonymous_images_coexist() {
        let store = ImageStore::new();
        store.place(placed(0, 0));
        store.place(placed(0, 0));
        assert_eq!(
            store.snapshot().placed.len(),
            2,
            "id 0 is a fresh placement each time"
        );
    }

    #[test]
    fn delete_all_clears_everything() {
        let store = ImageStore::new();
        store.place(placed(1, 0));
        store.place(placed(2, 0));
        store.delete(&del(b'A', 0, 0));
        assert!(store.snapshot().placed.is_empty());
    }

    #[test]
    fn delete_by_id_leaves_others() {
        let store = ImageStore::new();
        store.place(placed(1, 0));
        store.place(placed(2, 0));
        store.delete(&del(b'i', 1, 0));
        let left = store.snapshot().placed;
        assert_eq!(left.len(), 1);
        assert_eq!(left[0].id, 2);
    }

    #[test]
    fn unknown_selector_is_a_no_op() {
        let store = ImageStore::new();
        store.place(placed(1, 0));
        // `z` (by z-index) isn't modeled; the image must survive.
        store.delete(&del(b'z', 0, 0));
        assert_eq!(store.snapshot().placed.len(), 1);
    }

    #[test]
    fn overflow_drops_the_oldest() {
        let store = ImageStore::new();
        for i in 0..(MAX_IMAGES as u32 + 5) {
            store.place(placed(i + 1, 0));
        }
        let left = store.snapshot().placed;
        assert_eq!(left.len(), MAX_IMAGES);
        assert_eq!(left[0].id, 6, "the five oldest aged out");
    }

    #[test]
    fn replacing_a_frame_retires_the_old_render_image() {
        let store = ImageStore::new();
        store.place(placed(7, 1));
        let image = store.snapshot().placed.pop().unwrap();
        assert!(store.claim_for_paint(&image));
        // A same-id re-transmit (what a 60fps browser does) must retire the old
        // frame's render image so the paint path can evict its atlas tile.
        store.place(placed(7, 1));
        assert_eq!(store.snapshot().placed.len(), 1, "still one live placement");
        assert_eq!(
            store.take_retired().len(),
            1,
            "the superseded frame is retired"
        );
        assert!(store.take_retired().is_empty(), "draining is one-shot");
    }

    #[test]
    fn deletes_and_clear_retire_render_images() {
        let store = ImageStore::new();
        store.place(placed(1, 0));
        store.place(placed(2, 0));
        for image in store.snapshot().placed {
            assert!(store.claim_for_paint(&image));
        }
        let _ = store.take_retired(); // drain the (none) from placement
        store.delete(&del(b'i', 1, 0));
        assert_eq!(
            store.take_retired().len(),
            1,
            "the deleted frame is retired"
        );
        store.clear();
        assert_eq!(
            store.take_retired().len(),
            1,
            "clear retires the survivor too"
        );
    }

    #[test]
    fn unpainted_replacements_do_not_accumulate_retired_pixels() {
        let store = ImageStore::new();
        for _ in 0..100 {
            store.place(placed(7, 1));
        }
        assert_eq!(store.snapshot().placed.len(), 1);
        assert!(
            store.take_retired().is_empty(),
            "a background tab never uploaded these frames to the atlas"
        );
    }

    #[test]
    fn release_drains_retired_and_current_atlas_images() {
        let store = ImageStore::new();
        store.place(placed(1, 0));
        store.place(placed(2, 0));
        for image in store.snapshot().placed {
            assert!(store.claim_for_paint(&image));
        }
        store.delete(&delete_id(1));

        assert_eq!(
            store.take_for_release().len(),
            2,
            "release evicts both a retired frame and the current painted frame"
        );
        assert!(store.snapshot().placed.is_empty());
        assert!(store.take_for_release().is_empty());
    }

    #[test]
    fn release_deduplicates_render_image_shared_by_stored_and_placed() {
        let store = ImageStore::new();
        let decoded = decode(&mut red_pixel()).unwrap();
        // `a=T` puts the same Arc<RenderImage> in both `stored[7]` and `placed[(7, 0)]`.
        store.insert_image(frame(7), decoded);
        let placed_img = store.snapshot().placed.pop().unwrap();
        assert!(store.claim_for_paint(&placed_img));

        let released = store.take_for_release();
        assert_eq!(
            released.len(),
            1,
            "shared Arc<RenderImage> must be returned once for atlas eviction"
        );
    }

    #[test]
    fn stale_snapshot_cannot_be_claimed_after_replacement() {
        let store = ImageStore::new();
        store.place(placed(7, 1));
        let stale = store.snapshot().placed.pop().unwrap();
        store.place(placed(7, 1));

        assert!(
            !store.claim_for_paint(&stale),
            "a snapshot replaced before paint must not allocate an orphan atlas tile"
        );
    }

    fn frame(id: u32) -> PendingFrame {
        PendingFrame {
            img: Image { id, ..red_pixel() },
            anchor_row: 0,
            anchor_col: 0,
        }
    }

    fn transmit_frame(id: u32) -> PendingFrame {
        PendingFrame {
            img: Image {
                id,
                display: false,
                ..red_pixel()
            },
            anchor_row: 0,
            anchor_col: 0,
        }
    }

    fn delete_id(id: u32) -> ImageDelete {
        del(b'I', id, 0)
    }

    /// The worker decodes off-thread and places what it receives. A single frame
    /// lands in the store, at the anchor the reader captured.
    #[test]
    fn worker_decodes_and_places_off_thread() {
        let store = ImageStore::new();
        let woken = Arc::new(std::sync::atomic::AtomicUsize::new(0));
        let w = woken.clone();
        let worker = DecodeWorker::spawn(store.clone(), move || {
            w.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
        });
        worker.submit(frame(7));
        drop(worker); // joins the thread, so the decode is finished on return
        let placed = store.snapshot().placed;
        assert_eq!(placed.len(), 1);
        assert_eq!(placed[0].id, 7);
        assert!(
            woken.load(std::sync::atomic::Ordering::SeqCst) >= 1,
            "a successful decode wakes the view"
        );
    }

    /// A burst of same-id frames (what a re-transmitting browser produces faster
    /// than the decoder drains) collapses to a single live placement — stale
    /// frames are coalesced away rather than each costing an inflate.
    #[test]
    fn worker_coalesces_a_same_id_burst_to_one_placement() {
        let store = ImageStore::new();
        let worker = DecodeWorker::spawn(store.clone(), || {});
        for _ in 0..50 {
            worker.submit(frame(9));
        }
        drop(worker); // drains + joins
        assert_eq!(
            store.snapshot().placed.len(),
            1,
            "a same-id burst leaves exactly one live frame"
        );
    }

    #[test]
    fn same_id_burst_is_bounded_before_decoder_can_drain() {
        use std::sync::Barrier;

        let store = ImageStore::new();
        let entered = Arc::new(Barrier::new(2));
        let release = Arc::new(Barrier::new(2));
        let blocked = Arc::new(std::sync::atomic::AtomicBool::new(false));
        let worker = DecodeWorker::spawn_with_decoder(store, || {}, {
            let entered = entered.clone();
            let release = release.clone();
            move |img| {
                if !blocked.swap(true, Ordering::SeqCst) {
                    entered.wait();
                    release.wait();
                }
                decode(img)
            }
        });

        worker.submit(frame(9));
        entered.wait();
        for _ in 0..16 {
            worker.submit(frame(9));
        }
        let pending = worker.pending_frames();
        release.wait();
        drop(worker);

        assert_eq!(
            pending, 1,
            "same-id frames must replace the pending frame before decode"
        );
    }

    #[test]
    fn delete_cancels_a_frame_already_being_decoded() {
        use std::sync::Barrier;

        let store = ImageStore::new();
        let entered = Arc::new(Barrier::new(2));
        let release = Arc::new(Barrier::new(2));
        let worker = DecodeWorker::spawn_with_decoder(store.clone(), || {}, {
            let entered = entered.clone();
            let release = release.clone();
            move |img| {
                entered.wait();
                release.wait();
                decode(img)
            }
        });

        worker.submit(frame(9));
        entered.wait();
        worker.delete(&delete_id(9));
        release.wait();
        drop(worker);

        assert!(
            store.snapshot().placed.is_empty(),
            "an in-flight frame deleted before decode completed must stay deleted"
        );
    }

    #[test]
    fn delete_all_cancels_an_anonymous_frame_already_being_decoded() {
        use std::sync::Barrier;

        let store = ImageStore::new();
        let entered = Arc::new(Barrier::new(2));
        let release = Arc::new(Barrier::new(2));
        let worker = DecodeWorker::spawn_with_decoder(store.clone(), || {}, {
            let entered = entered.clone();
            let release = release.clone();
            move |img| {
                entered.wait();
                release.wait();
                decode(img)
            }
        });

        worker.submit(frame(0));
        entered.wait();
        worker.delete(&del(b'A', 0, 0));
        release.wait();
        drop(worker);

        assert!(
            store.snapshot().placed.is_empty(),
            "delete-all must cancel anonymous in-flight frames too"
        );
    }

    #[test]
    fn retransmit_after_delete_wins_over_the_old_in_flight_frame() {
        use std::sync::Barrier;

        let store = ImageStore::new();
        let entered = Arc::new(Barrier::new(2));
        let release = Arc::new(Barrier::new(2));
        let blocked = Arc::new(AtomicBool::new(false));
        let worker = DecodeWorker::spawn_with_decoder(store.clone(), || {}, {
            let entered = entered.clone();
            let release = release.clone();
            move |img| {
                if !blocked.swap(true, Ordering::SeqCst) {
                    entered.wait();
                    release.wait();
                }
                decode(img)
            }
        });

        worker.submit(frame(9));
        entered.wait();
        worker.delete(&delete_id(9));
        let mut replacement = frame(9);
        replacement.anchor_row = 42;
        worker.submit(replacement);
        release.wait();
        drop(worker);

        let placed = store.snapshot().placed;
        assert_eq!(placed.len(), 1);
        assert_eq!(
            placed[0].anchor_row, 42,
            "the pre-delete decode must not overwrite its retransmission"
        );
    }

    /// Distinct ids are independent placements — coalescing is per id, so two
    /// different images both survive.
    #[test]
    fn worker_keeps_distinct_ids() {
        let store = ImageStore::new();
        let worker = DecodeWorker::spawn(store.clone(), || {});
        worker.submit(frame(1));
        worker.submit(frame(2));
        drop(worker);
        let mut ids: Vec<u32> = store.snapshot().placed.iter().map(|p| p.id).collect();
        ids.sort_unstable();
        assert_eq!(ids, vec![1, 2]);
    }

    #[test]
    fn transmit_only_stores_without_placing_and_direct_place_uses_cache() {
        let store = ImageStore::new();
        let worker = DecodeWorker::spawn(store.clone(), || {});
        worker.submit(transmit_frame(42));
        drop(worker);

        let snap = store.snapshot();
        assert!(snap.placed.is_empty(), "a=t must not create a placement");
        assert!(snap.stored(42).is_some(), "a=t must cache the image");

        // Now place it via `a=p` (`U=0`).
        assert!(store.place_from_command(
            ImagePlacement {
                id: 42,
                number: 0,
                placement: 3,
                cols: 12,
                rows: 6,
                unicode_placeholder: false,
            },
            10,
            4,
        ));
        let snap = store.snapshot();
        assert_eq!(snap.placed.len(), 1);
        assert_eq!(snap.placed[0].id, 42);
        assert_eq!(snap.placed[0].placement, 3);
        assert_eq!(
            (snap.placed[0].anchor_row, snap.placed[0].anchor_col),
            (10, 4)
        );
        assert_eq!((snap.placed[0].cols, snap.placed[0].rows), (12, 6));
    }

    #[test]
    fn direct_place_arriving_before_transmit_decode_materializes_on_completion() {
        use std::sync::Barrier;

        let store = ImageStore::new();
        let entered = Arc::new(Barrier::new(2));
        let release = Arc::new(Barrier::new(2));
        let worker = DecodeWorker::spawn_with_decoder(store.clone(), || {}, {
            let entered = entered.clone();
            let release = release.clone();
            move |img| {
                entered.wait();
                release.wait();
                decode(img)
            }
        });

        worker.submit(transmit_frame(55));
        entered.wait();
        // `a=p` arrives while `a=t` is still decoding on the worker thread.
        assert!(!worker.place(
            ImagePlacement {
                id: 55,
                number: 0,
                placement: 2,
                cols: 8,
                rows: 4,
                unicode_placeholder: false,
            },
            7,
            3,
        ));
        assert!(store.snapshot().placed.is_empty());

        release.wait();
        drop(worker);

        let snap = store.snapshot();
        assert_eq!(snap.placed.len(), 1);
        assert_eq!(snap.placed[0].id, 55);
        assert_eq!(snap.placed[0].placement, 2);
        assert_eq!(
            (snap.placed[0].anchor_row, snap.placed[0].anchor_col),
            (7, 3)
        );
        assert_eq!((snap.placed[0].cols, snap.placed[0].rows), (8, 4));
    }

    #[test]
    fn direct_place_waits_for_in_flight_reupload_instead_of_binding_stale_cache() {
        use std::sync::Barrier;

        let store = ImageStore::new();
        // Seed cache with red pixels for id 5.
        let v1_decoded = decode(&mut red_pixel()).unwrap();
        store.insert_image(transmit_frame(5), v1_decoded);

        // Start an in-flight re-upload of id 5 with green pixels (RGBA [0, 255, 0, 255]).
        let entered = Arc::new(Barrier::new(2));
        let release = Arc::new(Barrier::new(2));
        let worker = DecodeWorker::spawn_with_decoder(store.clone(), || {}, {
            let entered = entered.clone();
            let release = release.clone();
            move |img| {
                entered.wait();
                release.wait();
                decode(img)
            }
        });

        let mut v2 = transmit_frame(5);
        v2.img.data = vec![0x00, 0xff, 0x00, 0xff];
        worker.submit(v2);
        entered.wait();

        // `a=p, U=0, i=5` arrives while v2 is still decoding: must queue for v2,
        // NOT immediately place stale v1.
        assert!(!worker.place(
            ImagePlacement {
                id: 5,
                number: 0,
                placement: 1,
                cols: 4,
                rows: 2,
                unicode_placeholder: false,
            },
            3,
            1,
        ));
        assert!(store.snapshot().placed.is_empty());

        release.wait();
        drop(worker);

        let snap = store.snapshot();
        assert_eq!(snap.placed.len(), 1);
        // BGRA for green is [0, 255, 0, 255].
        assert_eq!(
            snap.placed[0].data.as_bytes(0).unwrap(),
            &[0x00, 0xff, 0x00, 0xff]
        );
    }

    #[test]
    fn snacks_nvim_virtual_placement_hide_and_redisplay_preserves_cache() {
        let store = ImageStore::new();
        let worker = DecodeWorker::spawn(store.clone(), || {});
        worker.submit(transmit_frame(100));
        drop(worker);

        let vp_cmd = ImagePlacement {
            id: 100,
            number: 0,
            placement: 11,
            cols: 20,
            rows: 10,
            unicode_placeholder: true,
        };
        assert!(store.place_from_command(vp_cmd, 0, 0));
        {
            let snap = store.snapshot();
            let stored = snap.stored(100).unwrap();
            assert!(store.claim_stored_for_paint(stored));
            assert_eq!(
                snap.virtual_placement(100, 11),
                Some(&VirtualPlacement {
                    id: 100,
                    placement: 11,
                    cols: 20,
                    rows: 10,
                    seq: 0,
                })
            );
        }

        // snacks.nvim hides preview using lowercase `d=i`: placement goes away,
        // cached image MUST stay intact and NOT be retired.
        store.delete(&del(b'i', 100, 0));
        assert!(store.take_retired().is_empty());
        {
            let snap = store.snapshot();
            assert!(snap.virtual_placement(100, 11).is_none());
            assert!(snap.stored(100).is_some(), "lowercase d=i must keep stored");
        }

        // Later re-display with only `a=p` works without re-transmitting.
        assert!(store.place_from_command(
            ImagePlacement {
                placement: 12,
                cols: 30,
                rows: 15,
                ..vp_cmd
            },
            0,
            0,
        ));
        let snap = store.snapshot();
        assert_eq!(
            snap.virtual_placement(100, 12),
            Some(&VirtualPlacement {
                id: 100,
                placement: 12,
                cols: 30,
                rows: 15,
                seq: 0,
            })
        );

        // Uppercase `d=I` frees cached image and retires the painted RenderImage once.
        store.delete(&del(b'I', 100, 0));
        assert!(store.snapshot().stored(100).is_none());
        assert_eq!(store.take_retired().len(), 1);
        assert!(store.take_retired().is_empty());
    }

    #[test]
    fn delete_by_id_and_placement_only_deletes_matching_placement() {
        let store = ImageStore::new();
        let decoded = decode(&mut red_pixel()).unwrap();
        store.insert_image(transmit_frame(20), decoded);
        store.place_from_command(
            ImagePlacement {
                id: 20,
                number: 0,
                placement: 1,
                cols: 4,
                rows: 2,
                unicode_placeholder: false,
            },
            0,
            0,
        );
        store.place_from_command(
            ImagePlacement {
                id: 20,
                number: 0,
                placement: 2,
                cols: 4,
                rows: 2,
                unicode_placeholder: false,
            },
            5,
            0,
        );

        // Delete only placement 1 with lowercase d=i.
        store.delete(&del(b'i', 20, 1));
        let snap = store.snapshot();
        assert_eq!(snap.placed.len(), 1);
        assert_eq!(snap.placed[0].placement, 2);
        assert!(snap.stored(20).is_some());

        // Uppercase d=I scoped to placement 1 keeps stored while placement 2 survives.
        store.delete(&del(b'I', 20, 1));
        assert!(store.snapshot().stored(20).is_some());

        // Uppercase d=I scoped to the last remaining placement (2) frees stored too.
        store.delete(&del(b'I', 20, 2));
        let snap = store.snapshot();
        assert!(snap.placed.is_empty());
        assert!(snap.stored(20).is_none());
    }

    #[test]
    fn delete_by_id_with_placement_downgrades_in_flight_when_other_placement_survives() {
        use std::sync::Barrier;

        let store = ImageStore::new();
        // Register virtual placement `(5, 2)` ahead of time.
        store.place_from_command(
            ImagePlacement {
                id: 5,
                number: 0,
                placement: 2,
                cols: 10,
                rows: 5,
                unicode_placeholder: true,
            },
            0,
            0,
        );

        let entered = Arc::new(Barrier::new(2));
        let release = Arc::new(Barrier::new(2));
        let worker = DecodeWorker::spawn_with_decoder(store.clone(), || {}, {
            let entered = entered.clone();
            let release = release.clone();
            move |img| {
                entered.wait();
                release.wait();
                decode(img)
            }
        });

        // Submit `a=T, i=5, p=1` in flight.
        let mut f = frame(5);
        f.img.placement = 1;
        worker.submit(f);
        entered.wait();

        // `d=I, i=5, p=1`: placement 2 still exists for id 5, so `a=T` must be
        // downgraded to SuppressDisplay (populating `stored[5]` without placing p=1).
        worker.delete(&del(b'I', 5, 1));
        release.wait();
        drop(worker);

        let snap = store.snapshot();
        assert!(snap.placed.is_empty(), "placement 1 must be suppressed");
        assert!(
            snap.stored(5).is_some(),
            "stored[5] must be populated for surviving placement 2"
        );
        assert!(snap.virtual_placement(5, 2).is_some());
    }

    #[test]
    fn delete_guards_ignore_zero_id_and_zero_placement() {
        use std::sync::Barrier;

        let store = ImageStore::new();
        store.place(placed(0, 0)); // anonymous placement
        let decoded = decode(&mut red_pixel()).unwrap();
        store.insert_image(frame(8), decoded); // id=8, placement=0

        // `d=i` / `d=I` with `id == 0` must NOT touch anonymous frames.
        store.delete(&del(b'i', 0, 0));
        store.delete(&del(b'I', 0, 0));
        assert_eq!(store.snapshot().placed.len(), 2);

        // `d=p` / `d=P` with `placement == 0` (e.g. cell delete `a=d,d=P,x=1,y=1`)
        // must NOT wipe `placement == 0` images or cancel in-flight `a=t` uploads.
        let entered = Arc::new(Barrier::new(2));
        let release = Arc::new(Barrier::new(2));
        let worker = DecodeWorker::spawn_with_decoder(store.clone(), || {}, {
            let entered = entered.clone();
            let release = release.clone();
            move |img| {
                entered.wait();
                release.wait();
                decode(img)
            }
        });

        worker.submit(transmit_frame(9));
        entered.wait();
        worker.delete(&del(b'P', 0, 0));
        release.wait();
        drop(worker);

        let snap = store.snapshot();
        assert_eq!(snap.placed.len(), 2);
        assert!(snap.stored(8).is_some());
        assert!(snap.stored(9).is_some());
    }

    #[test]
    fn delete_by_number_supports_lowercase_and_uppercase_semantics() {
        let store = ImageStore::new();
        let mut f = frame(10);
        f.img.number = 77;
        f.img.placement = 1;
        let decoded = decode(&mut red_pixel()).unwrap();
        store.insert_image(f, decoded);
        store.place_from_command(
            ImagePlacement {
                id: 0,
                number: 77,
                placement: 2,
                cols: 4,
                rows: 2,
                unicode_placeholder: false,
            },
            5,
            0,
        );

        // Lowercase `d=n, I=77, p=1` removes only placement 1 and keeps stored.
        store.delete(&ImageDelete {
            target: b'n',
            id: 0,
            number: 77,
            placement: 1,
        });
        let snap = store.snapshot();
        assert_eq!(snap.placed.len(), 1);
        assert_eq!(snap.placed[0].placement, 2);
        assert!(snap.stored(10).is_some());

        // Uppercase `d=N, I=77, p=2` deletes last placement and frees stored.
        store.delete(&ImageDelete {
            target: b'N',
            id: 0,
            number: 77,
            placement: 2,
        });
        let snap = store.snapshot();
        assert!(snap.placed.is_empty());
        assert!(snap.stored(10).is_none());
    }

    #[test]
    fn image_number_lookup_resolves_most_recently_uploaded_not_most_recently_used() {
        let store = ImageStore::new();
        // Upload #1 (id=1, number=99, red).
        let mut f1 = transmit_frame(1);
        f1.img.number = 99;
        let d1 = decode(&mut f1.img.clone()).unwrap();
        store.insert_image(f1, d1);

        // Upload #2 (id=2, number=99, green).
        let mut f2 = transmit_frame(2);
        f2.img.number = 99;
        f2.img.data = vec![0x00, 0xff, 0x00, 0xff];
        let d2 = decode(&mut f2.img.clone()).unwrap();
        store.insert_image(f2, d2);

        // Touch older upload #1 via explicit `i=1` so its `last_used` > #2's `last_used`.
        store.place_from_command(
            ImagePlacement {
                id: 1,
                number: 0,
                placement: 1,
                cols: 2,
                rows: 2,
                unicode_placeholder: true,
            },
            0,
            0,
        );

        // Now place by `I=99` (`id == 0`): must pick most recently uploaded (#2).
        assert!(store.place_from_command(
            ImagePlacement {
                id: 0,
                number: 99,
                placement: 5,
                cols: 2,
                rows: 2,
                unicode_placeholder: false,
            },
            0,
            0,
        ));
        let snap = store.snapshot();
        assert_eq!(snap.placed.len(), 1);
        assert_eq!(snap.placed[0].id, 2);
        assert_eq!(
            snap.placed[0].data.as_bytes(0).unwrap(),
            &[0x00, 0xff, 0x00, 0xff]
        );
    }

    #[test]
    fn shared_render_image_is_not_retired_until_all_references_are_gone() {
        let store = ImageStore::new();
        let decoded = decode(&mut red_pixel()).unwrap();
        // `a=T` populates both `stored[7]` and `placed[(7, 0)]` sharing the same Arc.
        store.insert_image(frame(7), decoded);
        let placed_img = store.snapshot().placed.pop().unwrap();
        assert!(store.claim_for_paint(&placed_img));

        // Lowercase `d=i` drops `placed` while `stored[7]` still holds the Arc.
        store.delete(&del(b'i', 7, 0));
        assert!(
            store.take_retired().is_empty(),
            "must not retire while stored still holds the RenderImage"
        );

        // Uppercase `d=I` drops `stored[7]`; now zero references remain → retire once.
        store.delete(&del(b'I', 7, 0));
        assert_eq!(store.take_retired().len(), 1);
        assert!(store.take_retired().is_empty());
    }

    #[test]
    fn lowercase_delete_does_not_cancel_in_flight_transmit_only_upload() {
        use std::sync::Barrier;

        let store = ImageStore::new();
        let entered = Arc::new(Barrier::new(2));
        let release = Arc::new(Barrier::new(2));
        let worker = DecodeWorker::spawn_with_decoder(store.clone(), || {}, {
            let entered = entered.clone();
            let release = release.clone();
            move |img| {
                entered.wait();
                release.wait();
                decode(img)
            }
        });

        worker.submit(transmit_frame(33));
        entered.wait();
        worker.delete(&del(b'i', 33, 0));
        release.wait();
        drop(worker);

        assert!(
            store.snapshot().stored(33).is_some(),
            "lowercase d=i must not cancel an in-flight a=t upload"
        );
    }

    #[test]
    fn failed_decode_clears_stale_pending_direct_placements() {
        use std::sync::Barrier;

        let store = ImageStore::new();
        let entered = Arc::new(Barrier::new(2));
        let release = Arc::new(Barrier::new(2));
        let worker = DecodeWorker::spawn_with_decoder(store.clone(), || {}, {
            let entered = entered.clone();
            let release = release.clone();
            move |_img| {
                entered.wait();
                release.wait();
                None // simulate corrupt image decode failure
            }
        });

        worker.submit(transmit_frame(66));
        entered.wait();
        assert!(!worker.place(
            ImagePlacement {
                id: 66,
                number: 0,
                placement: 1,
                cols: 4,
                rows: 2,
                unicode_placeholder: false,
            },
            9,
            1,
        ));
        release.wait();
        drop(worker);

        // A later fresh `a=t` for id 66 must NOT resurrect the stale pending
        // direct placement from the failed decode.
        let decoded = decode(&mut red_pixel()).unwrap();
        store.insert_image(transmit_frame(66), decoded);
        assert!(store.snapshot().placed.is_empty());
    }

    #[test]
    fn stored_cache_evicts_lru_and_cleans_up_virtual_placements() {
        // Each 2x2 RGBA image is 16 bytes; budget 32 bytes fits at most 2 images.
        let store = ImageStore::with_stored_budget(32);
        let mk = |id: u32| {
            let mut img = Image {
                id,
                width: 2,
                height: 2,
                data: vec![0xff; 16],
                display: false,
                ..red_pixel()
            };
            let decoded = decode(&mut img).unwrap();
            (
                PendingFrame {
                    img,
                    anchor_row: 0,
                    anchor_col: 0,
                },
                decoded,
            )
        };

        let (f1, d1) = mk(1);
        store.insert_image(f1, d1);
        let (f2, d2) = mk(2);
        store.insert_image(f2, d2);
        // Mark both painted, register virtual placements for both, then touch 1 so 2 is LRU.
        assert!(store.claim_stored_for_paint(store.snapshot().stored(1).unwrap()));
        assert!(store.claim_stored_for_paint(store.snapshot().stored(2).unwrap()));
        store.place_from_command(
            ImagePlacement {
                id: 2,
                number: 0,
                placement: 1,
                cols: 2,
                rows: 2,
                unicode_placeholder: true,
            },
            0,
            0,
        );
        store.place_from_command(
            ImagePlacement {
                id: 1,
                number: 0,
                placement: 1,
                cols: 2,
                rows: 2,
                unicode_placeholder: true,
            },
            0,
            0,
        );

        let (f3, d3) = mk(3);
        store.insert_image(f3, d3);

        let snap = store.snapshot();
        assert!(snap.stored(1).is_some(), "recently used image 1 survives");
        assert!(snap.stored(2).is_none(), "LRU image 2 is evicted");
        assert!(
            snap.virtual_placement(2, 1).is_none(),
            "virtual placements for LRU-evicted image 2 must be removed"
        );
        assert!(snap.stored(3).is_some(), "newly inserted image 3 survives");
        assert_eq!(
            store.take_retired().len(),
            1,
            "evicted painted image 2 is retired"
        );
    }

    #[test]
    fn virtual_placements_are_strictly_bounded_for_live_images() {
        let store = ImageStore::with_virtual_placement_cap(3);
        let decoded = decode(&mut red_pixel()).unwrap();
        store.insert_image(transmit_frame(1), decoded);

        for p in 1..=5 {
            store.place_from_command(
                ImagePlacement {
                    id: 1,
                    number: 0,
                    placement: p,
                    cols: p,
                    rows: p,
                    unicode_placeholder: true,
                },
                0,
                0,
            );
        }

        let snap = store.snapshot();
        assert!(snap.virtual_placement(1, 1).is_none());
        assert!(snap.virtual_placement(1, 2).is_none());
        assert!(snap.virtual_placement(1, 3).is_some());
        assert!(snap.virtual_placement(1, 4).is_some());
        assert!(snap.virtual_placement(1, 5).is_some());
    }

    #[test]
    fn take_paint_state_and_claim_placeholder_if_avoid_cloning_and_track_painted() {
        let store = ImageStore::new();
        let decoded = decode(&mut red_pixel()).unwrap();
        store.insert_image(transmit_frame(10), decoded);
        store.place_from_command(
            ImagePlacement {
                id: 10,
                number: 0,
                placement: 3,
                cols: 8,
                rows: 4,
                unicode_placeholder: true,
            },
            0,
            0,
        );

        let (retired, placed) = store.take_paint_state();
        assert!(retired.is_empty());
        assert!(placed.is_empty());

        // Returning None from layout must not mark the image as painted.
        let skipped = store.claim_placeholder_if(10, 3, |_, _| None::<()>);
        assert!(skipped.is_none());
        assert!(
            !store
                .snapshot()
                .stored(10)
                .unwrap()
                .painted
                .load(Ordering::Acquire)
        );

        // Returning Some claims the image and resolves unique fallback when placement_id == 0.
        let claimed = store.claim_placeholder_if(10, 0, |stored, vp| {
            Some((stored.width_px, stored.height_px, vp.cols, vp.rows))
        });
        let (data, dims) = claimed.expect("unique virtual placement should resolve");
        assert_eq!(dims, (1, 1, 8, 4));
        assert!(
            store
                .snapshot()
                .stored(10)
                .unwrap()
                .painted
                .load(Ordering::Acquire)
        );

        // Freeing the stored image now retires the painted RenderImage.
        store.delete(&ImageDelete {
            target: b'I',
            id: 10,
            number: 0,
            placement: 0,
        });
        let (retired, placed) = store.take_paint_state();
        assert!(placed.is_empty());
        assert_eq!(retired.len(), 1);
        assert!(Arc::ptr_eq(&retired[0], &data));
    }
}
