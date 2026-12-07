//! Client-side kitty-graphics image store (issue #213).
//!
//! The daemon lifts image transmissions, placements, and deletes out of the PTY
//! byte stream and forwards them out-of-band as compact frames
//! (`DaemonMsg::Image` / `DaemonMsg::PlaceImage` / `DaemonMsg::DeleteImage` —
//! see [`tty7_core::core::kitty_graphics`]). This module is the client end: it
//! decodes each frame into a GPUI [`RenderImage`], caches transmitted images by
//! id for reuse by `a=p` and `U=1` Unicode placeholders, tracks direct and
//! virtual placements, and exposes paint state plus on-demand placeholder
//! lookups so the element can blit them over the character grid.
//!
//! # Why anchor by absolute row
//!
//! A direct placement's position has to survive scrolling. A kitty image is
//! placed at the cursor cell as it stood when its command appeared in the
//! stream; once recorded, the grid keeps scrolling under it. We store the row
//! as an absolute index from the top of scrollback (`history_size +
//! cursor_line`). `display_offset` is not part of the anchor: while the user
//! is scrolled into history the cursor line is still the active screen, and
//! subtracting the offset would pin a graphic that arrives during that review
//! to the history row under the viewport. Paint converts back with
//! `anchor_row - history_size + display_offset`, which puts the image on the
//! active screen (below the viewport while scrolled, on the cursor once the
//! view returns to the bottom).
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

use std::collections::{HashMap, HashSet, VecDeque};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Condvar, Mutex};
use std::thread::JoinHandle;

use gpui::RenderImage;
use image::{Frame, RgbaImage};
use smallvec::SmallVec;

use tty7_core::core::kitty_graphics::{Image, ImageDelete, ImagePlacement, WireFormat};

/// Cap on direct placements retained at once. Multiplexers like `herdr` slice
/// each image into one `r=1` placement per row sharing a single cached texture,
/// so 1024 accommodates many sliced images while still bounding a sender that
/// transmits without ever deleting.
const MAX_IMAGES: usize = 1024;

/// Cap on stored (cached) images retained per pane.
const MAX_STORED_IMAGES: usize = 256;

/// Cap on decoded RGBA bytes retained in the stored-image cache per pane.
const MAX_STORED_BYTES: usize = 256 * 1024 * 1024;

/// Cap on virtual placements (`U=1`) retained per pane.
const MAX_VIRTUAL_PLACEMENTS: usize = 1024;

/// Cap on `a=p` placements waiting on an in-flight decode, counted separately
/// for direct (`U=0`) and virtual (`U=1`) entries in the one pending list.
const MAX_PENDING_DIRECT: usize = 512;
const MAX_PENDING_VIRTUAL: usize = 512;

/// Cursor and screen origin captured when an `a=d,d=p` arrives, so `x=0`/`y=0`
/// resolve to the active cursor and a 1-based `y=` maps onto the active screen.
#[derive(Clone, Copy, Debug)]
pub struct DeleteCursor {
    /// Absolute row of the active-screen cursor (`history_size + cursor_line`).
    pub abs_row: i64,
    pub col: usize,
    /// Absolute row of active-screen row 0 (`history_size`). A 1-based `y=`
    /// is measured from this row, not from `history_size - display_offset`.
    pub screen_origin: i64,
}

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
    /// Source-image pixel crop rect (`x=`, `y=`, `w=`, `h=`); `0` for `src_w`/`src_h`
    /// means "to the right/bottom edge of the image".
    pub src_x: u32,
    pub src_y: u32,
    pub src_w: u32,
    pub src_h: u32,
    /// Sub-cell pixel offset within the anchor cell (`X=`, `Y=`).
    pub cell_x: u32,
    pub cell_y: u32,
    /// The kitty image id (`i=`), image number (`I=`), and placement id (`p=`),
    /// for targeted deletes. `id == 0 && number == 0` is an anonymous image,
    /// removable only by a delete-all.
    pub id: u32,
    pub number: u32,
    pub placement: u32,
    /// Set immediately before the paint path hands this frame to GPUI. Frames
    /// replaced before their first paint have no atlas allocation to evict and
    /// can release their pixel buffer immediately. Shared with the owning
    /// cached image when both exist so retirement tracks atlas residency across
    /// all live references.
    pub painted: Arc<AtomicBool>,
}

impl PlacedImage {
    fn from_placement(
        data: Arc<RenderImage>,
        (anchor_row, anchor_col): (i64, usize),
        (width_px, height_px): (u32, u32),
        (id, number): (u32, u32),
        placement: ImagePlacement,
        painted: Arc<AtomicBool>,
    ) -> Self {
        Self {
            data,
            anchor_row,
            anchor_col,
            width_px,
            height_px,
            cols: placement.cols,
            rows: placement.rows,
            src_x: placement.src_x,
            src_y: placement.src_y,
            src_w: placement.src_w,
            src_h: placement.src_h,
            cell_x: placement.cell_x,
            cell_y: placement.cell_y,
            id,
            number,
            placement: placement.placement,
            painted,
        }
    }
}

/// Pixel and requested cell-span dimensions of a resolved virtual placement,
/// passed to [`ImageStore::claim_placeholder_if`].
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct PlaceholderDims {
    pub width_px: u32,
    pub height_px: u32,
    pub cols: u32,
    pub rows: u32,
}

/// A decoded image retained in the pane's cache for reuse by `a=p` or `U=1`
/// Unicode placeholders.
#[derive(Clone)]
struct StoredImage {
    id: u32,
    number: u32,
    data: Arc<RenderImage>,
    width_px: u32,
    height_px: u32,
    byte_size: usize,
    painted: Arc<AtomicBool>,
    /// Monotonic counter set on upload only, for resolving `I=` (image number)
    /// to the most recently uploaded image per the Kitty spec.
    created_seq: u64,
    /// Monotonic counter bumped on upload and placement, for LRU eviction.
    last_used: u64,
}

/// A virtual placement (`U=1`) rendered wherever `U+10EEEE` placeholder cells
/// reference `(id, placement)`.
#[derive(Clone, Copy, Debug)]
struct VirtualPlacement {
    cols: u32,
    rows: u32,
    seq: u64,
}

/// An `a=p` that arrived while its image was still queued or decoding.
/// `placement.unicode_placeholder` says whether replay builds a
/// [`VirtualPlacement`] or a direct [`PlacedImage`].
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
struct PendingPlacement {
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
struct ImageSnapshot {
    placed: Vec<PlacedImage>,
    stored: HashMap<u32, StoredImage>,
    virtual_placements: HashMap<(u32, u32), VirtualPlacement>,
}

#[cfg(test)]
impl ImageSnapshot {
    fn stored(&self, id: u32) -> Option<&StoredImage> {
        self.stored.get(&id)
    }

    fn virtual_placement(&self, id: u32, placement: u32) -> Option<&VirtualPlacement> {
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
/// grows without bound (see [`take_paint_state`](ImageStore::take_paint_state)).
/// The reader can't touch the atlas — that needs `&mut Window` — so it parks
/// the superseded `Arc`s here once no live `stored` or `placed` entry
/// references them, and the paint path drains and drops them.
struct StoreInner {
    placed: Vec<PlacedImage>,
    stored: HashMap<u32, StoredImage>,
    stored_bytes: usize,
    max_stored_bytes: usize,
    virtual_placements: HashMap<(u32, u32), VirtualPlacement>,
    max_virtual_placements: usize,
    pending_placements: Vec<PendingPlacement>,
    retired: Vec<Arc<RenderImage>>,
    seq: u64,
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
            pending_placements: Vec::new(),
            retired: Vec::new(),
            seq: 0,
            next_synthetic_id: u32::MAX,
        }
    }
}

impl StoreInner {
    fn next_seq(&mut self) -> u64 {
        self.seq = self.seq.wrapping_add(1);
        self.seq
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

    fn remove_stored(&mut self, key: u32, removed: &mut Vec<(Arc<RenderImage>, Arc<AtomicBool>)>) {
        if let Some(s) = self.stored.remove(&key) {
            self.stored_bytes = self.stored_bytes.saturating_sub(s.byte_size);
            removed.push((s.data, s.painted));
        }
    }

    fn retain_placed(
        &mut self,
        mut keep: impl FnMut(&PlacedImage) -> bool,
        removed: &mut Vec<(Arc<RenderImage>, Arc<AtomicBool>)>,
    ) {
        self.placed.retain(|p| {
            let keep_it = keep(p);
            if !keep_it {
                removed.push((p.data.clone(), p.painted.clone()));
            }
            keep_it
        });
    }

    fn push_placed(
        &mut self,
        img: PlacedImage,
        removed: &mut Vec<(Arc<RenderImage>, Arc<AtomicBool>)>,
    ) {
        if img.id != 0 {
            self.retain_placed(
                |p| !(p.id == img.id && p.placement == img.placement),
                removed,
            );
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
        let seq = self.next_seq();
        self.virtual_placements
            .insert((id, placement), VirtualPlacement { cols, rows, seq });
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

    fn enqueue_pending_inner(
        &mut self,
        placement: ImagePlacement,
        anchor_row: i64,
        anchor_col: usize,
    ) {
        let unicode = placement.unicode_placeholder;
        self.pending_placements.retain(|pending| {
            !(pending.placement.unicode_placeholder == unicode
                && pending.placement.id == placement.id
                && pending.placement.number == placement.number
                && pending.placement.placement == placement.placement)
        });
        self.pending_placements.push(PendingPlacement {
            placement,
            anchor_row,
            anchor_col,
        });
        let cap = if unicode {
            MAX_PENDING_VIRTUAL
        } else {
            MAX_PENDING_DIRECT
        };
        let mut count = self
            .pending_placements
            .iter()
            .filter(|pending| pending.placement.unicode_placeholder == unicode)
            .count();
        while count > cap {
            let Some(index) = self
                .pending_placements
                .iter()
                .position(|pending| pending.placement.unicode_placeholder == unicode)
            else {
                break;
            };
            self.pending_placements.remove(index);
            count -= 1;
        }
    }

    fn has_any_placement_for(&self, id: u32) -> bool {
        let stored_number = self.stored.get(&id).map_or(0, |s| s.number);
        self.placed.iter().any(|p| p.id == id)
            || self
                .virtual_placements
                .keys()
                .any(|&(vp_id, _)| vp_id == id)
            || self.pending_placements.iter().any(|p| {
                p.placement.id == id
                    || (p.placement.id == 0
                        && stored_number != 0
                        && p.placement.number == stored_number)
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

    /// `(count, bytes)` of every distinct [`RenderImage`] held by `stored` or
    /// `placed`. Slices that share one `Arc` count once. Anonymous `a=T`
    /// frames live only in `placed` and still count.
    fn unique_image_usage(&self) -> (usize, usize) {
        let mut seen: HashSet<*const RenderImage> = HashSet::new();
        let mut total = 0usize;
        for stored in self.stored.values() {
            if seen.insert(Arc::as_ptr(&stored.data)) {
                total = total.saturating_add(stored.byte_size);
            }
        }
        for placed in &self.placed {
            if seen.insert(Arc::as_ptr(&placed.data)) {
                let bytes = (placed.width_px as usize)
                    .saturating_mul(placed.height_px as usize)
                    .saturating_mul(4);
                total = total.saturating_add(bytes);
            }
        }
        (seen.len(), total)
    }

    /// Drop placements that keep an evicted image's `Arc` alive, so the GPU
    /// atlas tile can be retired with the cache entry.
    fn detach_image(
        &mut self,
        key: u32,
        data: &Arc<RenderImage>,
        removed: &mut Vec<(Arc<RenderImage>, Arc<AtomicBool>)>,
    ) {
        self.virtual_placements.retain(|&(id, _), _| id != key);
        self.pending_placements
            .retain(|pending| pending.placement.id != key);
        self.retain_placed(
            |placed| placed.id != key && !Arc::ptr_eq(&placed.data, data),
            removed,
        );
    }

    fn over_unique_budget(&self) -> bool {
        let (count, bytes) = self.unique_image_usage();
        count > 1 && bytes > self.max_stored_bytes
    }

    fn evict_stored_lru(
        &mut self,
        keep_key: Option<u32>,
        keep_ptr: Option<*const RenderImage>,
        removed: &mut Vec<(Arc<RenderImage>, Arc<AtomicBool>)>,
    ) {
        // An anonymous `a=T` is not in `stored`. Drop older anonymous placements
        // first, but never the frame just inserted (`keep_ptr`). If that still
        // leaves the byte budget blown, the loop below frees named images by LRU
        // so the new frame stays on screen.
        if keep_key.is_none() {
            self.evict_placed_over_budget(keep_ptr, removed);
        }
        while self.stored.len() > MAX_STORED_IMAGES
            || (self.stored.len() > 1 && self.stored_bytes > self.max_stored_bytes)
            || self.over_unique_budget()
        {
            let Some((&evict_key, _)) = self
                .stored
                .iter()
                .filter(|&(&k, _)| Some(k) != keep_key)
                .min_by_key(|(_, v)| v.last_used)
            else {
                break;
            };
            if let Some(data) = self
                .stored
                .get(&evict_key)
                .map(|stored| stored.data.clone())
            {
                self.detach_image(evict_key, &data, removed);
            }
            self.remove_stored(evict_key, removed);
        }
        self.evict_placed_over_budget(keep_ptr, removed);
    }

    /// Anonymous placements are not in `stored`. Drop the oldest ones whose
    /// texture is not still cached until the deduped byte budget holds.
    /// `keep_ptr` is the anonymous frame just inserted and is never dropped
    /// here; a single remaining texture larger than the cap is kept too.
    fn evict_placed_over_budget(
        &mut self,
        keep_ptr: Option<*const RenderImage>,
        removed: &mut Vec<(Arc<RenderImage>, Arc<AtomicBool>)>,
    ) {
        while self.over_unique_budget() {
            let stored_ptrs: HashSet<*const RenderImage> = self
                .stored
                .values()
                .map(|stored| Arc::as_ptr(&stored.data))
                .collect();
            let Some(index) = self.placed.iter().position(|placed| {
                let ptr = Arc::as_ptr(&placed.data);
                !stored_ptrs.contains(&ptr) && Some(ptr) != keep_ptr
            }) else {
                break;
            };
            let placed = self.placed.remove(index);
            removed.push((placed.data, placed.painted));
        }
    }

    /// `d=p` / `d=P`: drop direct placements whose cell rectangle covers
    /// `(row, col)`. `d=P` also frees a stored image that no longer has a placement.
    fn delete_covering_cell(
        &mut self,
        del: &ImageDelete,
        cursor: Option<DeleteCursor>,
        removed: &mut Vec<(Arc<RenderImage>, Arc<AtomicBool>)>,
    ) {
        let Some(cursor) = cursor else {
            return;
        };
        let (row, col) = delete_cell(del, cursor);
        let id_ok = |id: u32, number: u32| {
            (del.id == 0 || id == del.id) && (del.number == 0 || number == del.number)
        };
        let mut affected: Vec<u32> = Vec::new();
        self.retain_placed(
            |placed| {
                let drop_it = id_ok(placed.id, placed.number)
                    && FrameSpan::from_placed(placed).covers(row, col);
                if drop_it && placed.id != 0 && !affected.contains(&placed.id) {
                    affected.push(placed.id);
                }
                !drop_it
            },
            removed,
        );
        self.pending_placements.retain(|pending| {
            if pending.placement.unicode_placeholder {
                return true;
            }
            let covers = FrameSpan {
                anchor_row: pending.anchor_row,
                anchor_col: pending.anchor_col,
                cols: pending.placement.cols,
                rows: pending.placement.rows,
            }
            .covers(row, col);
            !(id_ok(pending.placement.id, pending.placement.number) && covers)
        });
        if del.target == b'P' {
            for id in affected {
                if !self.has_any_placement_for(id) {
                    self.remove_stored(id, removed);
                }
            }
        }
    }
}

fn delete_cell(del: &ImageDelete, cursor: DeleteCursor) -> (i64, usize) {
    let col = if del.cell_x == 0 {
        cursor.col
    } else {
        del.cell_x.saturating_sub(1) as usize
    };
    let row = if del.cell_y == 0 {
        cursor.abs_row
    } else {
        cursor.screen_origin + i64::from(del.cell_y) - 1
    };
    (row, col)
}

#[derive(Clone, Copy, Debug)]
struct FrameSpan {
    anchor_row: i64,
    anchor_col: usize,
    cols: u32,
    rows: u32,
}

impl FrameSpan {
    fn from_placed(placed: &PlacedImage) -> Self {
        Self {
            anchor_row: placed.anchor_row,
            anchor_col: placed.anchor_col,
            cols: placed.cols,
            rows: placed.rows,
        }
    }

    /// `cols`/`rows` of 0 still cover the anchor cell.
    fn covers(self, row: i64, col: usize) -> bool {
        let cols = self.cols.max(1) as usize;
        let rows = i64::from(self.rows.max(1));
        col >= self.anchor_col
            && col < self.anchor_col.saturating_add(cols)
            && row >= self.anchor_row
            && row < self.anchor_row.saturating_add(rows)
    }

    /// Only a direct `a=T` (`display && !U=1`) occupies a cell. `a=t` and
    /// `U=1` must not be cancelled by `d=p` / `d=P`.
    fn direct(img: &Image, anchor_row: i64, anchor_col: usize) -> Option<Self> {
        (img.display && !img.unicode_placeholder).then_some(Self {
            anchor_row,
            anchor_col,
            cols: img.cols,
            rows: img.rows,
        })
    }
}

/// What an `a=p` placement resolved to, for the sender's acknowledgement.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct PlacementOutcome {
    /// Visible placement state changed; the view should repaint.
    pub visible: bool,
    /// The image the placement names is known: stored now, or an upload of it
    /// is still queued/decoding. kitty answers such a placement with `OK` and
    /// an unknown one with `ENOENT`.
    pub present: bool,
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
    #[cfg(test)]
    pub(crate) fn place(&self, img: PlacedImage) {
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
    fn insert_image(&self, frame: PendingFrame, decoded: (Arc<RenderImage>, u32, u32)) {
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

        if frame.img.id != 0
            && let Some(old) = inner
                .stored
                .get(&frame.img.id)
                .map(|stored| stored.data.clone())
        {
            // Re-uploading an existing `i=` (`a=t` or `a=T`) replaces the
            // pixels, so every placement of the previous upload is stale.
            // A first upload must not do this: an `a=p,U=1` can register a
            // virtual placement before the image has been stored.
            let key = frame.img.id;
            inner.retain_placed(
                |placed| placed.id != key && !Arc::ptr_eq(&placed.data, &old),
                &mut removed,
            );
            inner.virtual_placements.retain(|&(id, _), _| id != key);
        }

        if let Some(key) = store_key {
            let seq = inner.next_seq();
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
                    created_seq: seq,
                    last_used: seq,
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
                        src_x: 0,
                        src_y: 0,
                        src_w: 0,
                        src_h: 0,
                        cell_x: 0,
                        cell_y: 0,
                        id: store_key.unwrap_or(0),
                        number: frame.img.number,
                        placement: frame.img.placement,
                        painted: painted.clone(),
                    },
                    &mut removed,
                );
            }
        }

        if let Some(key) = store_key
            && !inner.pending_placements.is_empty()
        {
            let mut matched = Vec::new();
            let mut remaining = Vec::with_capacity(inner.pending_placements.len());
            for pending in inner.pending_placements.drain(..) {
                if upload_matches_placement(frame.img.id, frame.img.number, &pending.placement) {
                    matched.push(pending);
                } else {
                    remaining.push(pending);
                }
            }
            inner.pending_placements = remaining;
            for pending in matched {
                if pending.placement.unicode_placeholder {
                    inner.insert_virtual_placement(
                        key,
                        pending.placement.placement,
                        pending.placement.cols,
                        pending.placement.rows,
                    );
                } else {
                    inner.push_placed(
                        PlacedImage::from_placement(
                            data.clone(),
                            (pending.anchor_row, pending.anchor_col),
                            (width_px, height_px),
                            (key, frame.img.number),
                            pending.placement,
                            painted.clone(),
                        ),
                        &mut removed,
                    );
                }
            }
        }

        inner.evict_stored_lru(
            store_key,
            store_key.is_none().then_some(Arc::as_ptr(&data)),
            &mut removed,
        );
        inner.retire_candidates(removed);
    }

    fn enqueue_pending(&self, placement: ImagePlacement, anchor_row: i64, anchor_col: usize) {
        if let Ok(mut inner) = self.0.lock() {
            inner.enqueue_pending_inner(placement, anchor_row, anchor_col);
        }
    }

    fn clear_pending_for_upload(&self, id: u32, number: u32) {
        if id == 0 && number == 0 {
            return;
        }
        if let Ok(mut inner) = self.0.lock() {
            inner
                .pending_placements
                .retain(|p| !upload_matches_placement(id, number, &p.placement));
        }
    }

    /// Apply an `a=p` placement command.
    ///
    /// - `U=1` with `id != 0` registers that virtual placement immediately,
    ///   whether or not the image is already cached. `id == 0` resolves `I=`
    ///   from `stored` and returns `false` when it is not there. An upload
    ///   still queued or decoding is parked by [`DecodeInbox::place`] in
    ///   `pending_placements` and replayed when decode finishes.
    /// - `U=0` creates a direct [`PlacedImage`] from the cached image at
    ///   `(anchor_row, anchor_col)`, or buffers it in `pending_placements` if the
    ///   image has not finished decoding yet.
    ///
    /// Returns whether the visible placement state changed and whether the
    /// placement's image is known, so the caller can answer the sender.
    fn place_from_command(
        &self,
        placement: ImagePlacement,
        anchor_row: i64,
        anchor_col: usize,
    ) -> PlacementOutcome {
        let Ok(mut inner) = self.0.lock() else {
            return PlacementOutcome {
                visible: false,
                present: false,
            };
        };

        if placement.unicode_placeholder {
            let effective_id = if placement.id != 0 {
                placement.id
            } else {
                match inner.find_stored_key(0, placement.number) {
                    // An `I=` that resolves to nothing is as absent as an
                    // unknown `i=`; answer ENOENT rather than registering a
                    // placement that can never paint.
                    None => {
                        return PlacementOutcome {
                            visible: false,
                            present: false,
                        };
                    }
                    Some(id) => id,
                }
            };
            // A `U=1` placement may arrive before its image (the virtual
            // placement is registered either way), but the acknowledgement
            // still follows the store: kitty replies ENOENT when the image
            // does not exist, and a sender that retransmits is harmless here.
            let present = inner.stored.contains_key(&effective_id);
            let seq = inner.next_seq();
            if let Some(stored) = inner.stored.get_mut(&effective_id) {
                stored.last_used = seq;
            }
            inner.insert_virtual_placement(
                effective_id,
                placement.placement,
                placement.cols,
                placement.rows,
            );
            return PlacementOutcome {
                visible: true,
                present,
            };
        }

        let Some(key) = inner.find_stored_key(placement.id, placement.number) else {
            // Image is not in `stored` yet (e.g. `a=t` is still decoding on
            // `DecodeWorker`). Remember this placement so `insert_image` can
            // materialize it as soon as decode finishes. The acknowledgement
            // still reports what the store knows right now.
            inner.enqueue_pending_inner(placement, anchor_row, anchor_col);
            return PlacementOutcome {
                visible: false,
                present: false,
            };
        };

        let seq = inner.next_seq();
        let (data, number, width_px, height_px, painted) = {
            let stored = inner.stored.get_mut(&key).unwrap();
            stored.last_used = seq;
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
            PlacedImage::from_placement(
                data,
                (anchor_row, anchor_col),
                (width_px, height_px),
                (key, number),
                placement,
                painted,
            ),
            &mut removed,
        );
        inner.retire_candidates(removed);
        PlacementOutcome {
            visible: true,
            present: true,
        }
    }

    /// Apply a delete selector with full Kitty lowercase/uppercase semantics:
    /// - `d=a`: delete all visible placements (`placed`, `virtual_placements`,
    ///   `pending_placements`), **keep `stored`**.
    /// - `d=A`: delete all visible placements AND free all `stored` images.
    /// - `d=i`: delete matching placements (`del.id != 0 && id == del.id` and,
    ///   when `del.placement != 0`, `placement == del.placement`), **keep
    ///   `stored`**.
    /// - `d=I`: same placement deletion as `d=i`; also free `stored[del.id]`
    ///   when `del.placement == 0` or no placements remain for `del.id`.
    /// - `d=n` / `d=N`: like `d=i` / `d=I`, but only the upload of `I=` with the
    ///   greatest `created_seq` (the newest), not every image that shares the
    ///   number.
    /// - `d=p` / `d=P`: delete direct placements that cover the cell `(x, y)`.
    ///   `x`/`y` are 1-based screen coordinates; `0` uses the cursor on that
    ///   axis. Placement-id deletes stay on `d=i` with `p=`. `d=P` also frees
    ///   a stored image that no longer has a placement.
    ///
    /// Returns whether any placement still remains for `del` when `del.target`
    /// is `b'I'` or `b'N'` with `del.placement != 0`, so [`DecodeInbox::delete_at`]
    /// does not have to re-lock the store.
    fn delete(&self, del: &ImageDelete) -> bool {
        self.delete_at(del, None)
    }

    fn delete_at(&self, del: &ImageDelete, cursor: Option<DeleteCursor>) -> bool {
        let Ok(mut inner) = self.0.lock() else {
            return false;
        };
        let mut removed = Vec::new();
        if matches!(del.target, b'p' | b'P') {
            inner.delete_covering_cell(del, cursor, &mut removed);
            inner.retire_candidates(removed);
            return false;
        }
        let free_stored = del.target.is_ascii_uppercase();

        let target_id: Option<u32> = match del.target {
            b'a' | b'A' => {
                for p in inner.placed.drain(..) {
                    removed.push((p.data, p.painted));
                }
                inner.virtual_placements.clear();
                inner.pending_placements.clear();
                if free_stored {
                    for (_, s) in inner.stored.drain() {
                        removed.push((s.data, s.painted));
                    }
                    inner.stored_bytes = 0;
                }
                inner.retire_candidates(removed);
                return false;
            }
            b'i' | b'I' if del.id != 0 => Some(del.id),
            b'n' | b'N' if del.number != 0 => inner.find_stored_key(0, del.number),
            // A selector we don't model (or a guarded 0 id/number):
            // leave the store untouched. `d=p` is handled above.
            _ => return false,
        };

        let matches =
            |id: u32, p: u32| target_id == Some(id) && (del.placement == 0 || p == del.placement);

        inner.retain_placed(|p| !matches(p.id, p.placement), &mut removed);
        inner
            .virtual_placements
            .retain(|&(id, p), _| !matches(id, p));
        inner
            .pending_placements
            .retain(|pending| !matches(pending.placement.id, pending.placement.placement));

        let mut has_remaining = false;
        if free_stored {
            if let Some(id) = target_id {
                if del.placement != 0 && inner.has_any_placement_for(id) {
                    has_remaining = matches!(del.target, b'I' | b'N');
                } else {
                    inner.remove_stored(id, &mut removed);
                }
            }
            if del.target == b'N' && del.placement != 0 && !has_remaining {
                has_remaining = inner.placed.iter().any(|p| p.number == del.number)
                    || inner
                        .pending_placements
                        .iter()
                        .any(|p| p.placement.number == del.number);
            }
        }
        inner.retire_candidates(removed);
        has_remaining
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
            .map(|mut s| (std::mem::take(&mut s.retired), s.placed.clone()))
            .unwrap_or_default()
    }

    /// Look up one visible Unicode placeholder run in O(1), compute its layout
    /// via `layout`, and atomically claim the stored image for paint under the
    /// same lock — avoiding per-frame `HashMap` clones.
    pub fn claim_placeholder_if<T>(
        &self,
        image_id: u32,
        placement_id: u32,
        layout: impl FnOnce(PlaceholderDims) -> Option<T>,
    ) -> Option<(Arc<RenderImage>, T)> {
        let inner = self.0.lock().ok()?;
        let stored = inner.stored.get(&image_id)?;
        let vp = find_virtual_placement(&inner.virtual_placements, image_id, placement_id)?;
        let computed = layout(PlaceholderDims {
            width_px: stored.width_px,
            height_px: stored.height_px,
            cols: vp.cols,
            rows: vp.rows,
        })?;
        stored.painted.store(true, Ordering::Release);
        Some((stored.data.clone(), computed))
    }

    /// Snapshot the placed images, cached image metadata, and virtual
    /// placements (test helper).
    #[cfg(test)]
    fn snapshot(&self) -> ImageSnapshot {
        self.0
            .lock()
            .map(|s| ImageSnapshot {
                placed: s.placed.clone(),
                stored: s.stored.clone(),
                virtual_placements: s.virtual_placements.clone(),
            })
            .unwrap_or_default()
    }

    /// Claim one still-current direct placement immediately before painting it.
    ///
    /// The store lock closes the race with replacement: once this returns true,
    /// a replacing frame must retire the old atlas image once all live
    /// references are gone. If the snapshot is already stale, it is not painted
    /// and needs no later atlas cleanup.
    #[cfg(test)]
    pub fn claim_for_paint(&self, image: &PlacedImage) -> bool {
        self.claim_for_paint_batch(std::iter::once(image))
            .first()
            .copied()
            .unwrap_or(false)
    }

    /// Mark every still-current placement in `images` as painted under one lock.
    /// A stale snapshot (its `Arc` is no longer in `placed`) is left unpainted
    /// and must not be drawn. Pointer lookup makes this O(placed + images)
    /// instead of a linear scan per slice.
    pub fn claim_for_paint_batch<'a>(
        &self,
        images: impl IntoIterator<Item = &'a PlacedImage>,
    ) -> Vec<bool> {
        let images: Vec<&PlacedImage> = images.into_iter().collect();
        if images.is_empty() {
            return Vec::new();
        }
        let Ok(inner) = self.0.lock() else {
            return vec![false; images.len()];
        };
        let mut live: HashSet<*const RenderImage> = HashSet::with_capacity(inner.placed.len());
        for placed in &inner.placed {
            live.insert(Arc::as_ptr(&placed.data));
        }
        images
            .into_iter()
            .map(|image| {
                let current = live.contains(&Arc::as_ptr(&image.data));
                if current {
                    image.painted.store(true, Ordering::Release);
                }
                current
            })
            .collect()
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
                inner.pending_placements.clear();
                images
            })
            .unwrap_or_default()
    }

    /// Drop everything (the grid was cleared, so every anchor is meaningless).
    /// Painted frames are retired so their atlas tiles are still evicted.
    pub fn clear(&self) {
        self.delete(&ImageDelete {
            target: b'A',
            id: 0,
            number: 0,
            placement: 0,
            cell_x: 0,
            cell_y: 0,
        });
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
    keep_stored_data: bool,
    del: &ImageDelete,
    cursor: Option<DeleteCursor>,
    direct_span: Option<FrameSpan>,
) -> FrameDeleteAction {
    let matches = match del.target {
        b'a' | b'A' => true,
        b'i' | b'I' if del.id != 0 => {
            identity.id == del.id && (del.placement == 0 || identity.placement == del.placement)
        }
        b'n' | b'N' if del.number != 0 => {
            number == del.number && (del.placement == 0 || identity.placement == del.placement)
        }
        // `d=p` / `d=P` name a cell. Only a direct placement has a span;
        // `a=t` and `U=1` do not occupy a cell.
        b'p' | b'P' => cursor.zip(direct_span).is_some_and(|(cursor, span)| {
            let (row, col) = delete_cell(del, cursor);
            let id_ok =
                (del.id == 0 || identity.id == del.id) && (del.number == 0 || number == del.number);
            id_ok && span.covers(row, col)
        }),
        _ => false,
    };
    if !matches {
        return FrameDeleteAction::Keep;
    }
    if del.target.is_ascii_lowercase() {
        if !display {
            FrameDeleteAction::Keep
        } else if identity.id != 0 || number != 0 {
            FrameDeleteAction::SuppressDisplay
        } else {
            FrameDeleteAction::Cancel
        }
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
    direct_span: Option<FrameSpan>,
    action: Option<InFlightAction>,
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

    fn submit(&self, frame: PendingFrame) -> Vec<(u32, u32)> {
        let Ok(mut state) = self.state.lock() else {
            return Vec::new();
        };
        if state.closed {
            return Vec::new();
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
        let mut dropped = Vec::new();
        while state.pending.len() > MAX_PENDING_FRAMES
            || (state.pending.len() > 1 && state.pending_bytes > MAX_PENDING_BYTES)
        {
            if let Some(old) = state.pending.pop_front() {
                state.pending_bytes = state.pending_bytes.saturating_sub(old.frame.img.data.len());
                dropped.push((old.frame.img.id, old.frame.img.number));
                remove_latest_if(
                    &mut state.latest,
                    old.replaceable.then_some(old.identity),
                    old.sequence,
                );
            }
        }
        drop(state);
        self.ready.notify_one();
        dropped
    }

    /// Place an `a=p` command while keeping strict `inbox.state -> store.0`
    /// lock ordering. If a newer upload for the same image is still queued or
    /// decoding in `inbox`, a placement waits in `pending_placements`
    /// instead of binding to stale cached pixels.
    fn place(
        &self,
        placement: ImagePlacement,
        anchor_row: i64,
        anchor_col: usize,
        store: &ImageStore,
    ) -> PlacementOutcome {
        let Ok(state) = self.state.lock() else {
            return PlacementOutcome {
                visible: false,
                present: false,
            };
        };
        let in_flight_match = state.in_flight.is_some_and(|inf| {
            inf.action != Some(InFlightAction::Cancel)
                && upload_matches_placement(inf.identity.id, inf.number, &placement)
        });
        let pending_match = state.pending.iter().any(|queued| {
            upload_matches_placement(queued.identity.id, queued.frame.img.number, &placement)
        });
        if in_flight_match || pending_match {
            store.enqueue_pending(placement, anchor_row, anchor_col);
            // The upload is accepted (queued or decoding), so the image will
            // exist: kitty would have it in hand at this point and answer OK.
            return PlacementOutcome {
                visible: false,
                present: true,
            };
        }
        store.place_from_command(placement, anchor_row, anchor_col)
    }

    fn delete_at(&self, del: &ImageDelete, store: &ImageStore, cursor: Option<DeleteCursor>) {
        let Ok(mut state) = self.state.lock() else {
            return;
        };
        // `d=n` / `d=N` names a single image: the newest upload of that `I=`.
        // A frame still queued or decoding is newer than anything already in
        // `stored`, so only that frame is cancelled and the cache is left alone.
        let mut only_sequence = None;
        if matches!(del.target, b'n' | b'N') && del.number != 0 {
            // The newest upload of this `I=` is the one `d=n` names, whether or
            // not its `p=` matches. Filtering by placement first would skip
            // that upload and delete an older image in `stored` instead.
            // A frame already cancelled is not that upload.
            let mut best: Option<u64> = None;
            if let Some(in_flight) = state.in_flight
                && in_flight.action != Some(InFlightAction::Cancel)
                && in_flight.number == del.number
            {
                best = Some(in_flight.sequence);
            }
            for queued in &state.pending {
                if queued.frame.img.number == del.number
                    && best.is_none_or(|seq| queued.sequence >= seq)
                {
                    best = Some(queued.sequence);
                }
            }
            if let Some(sequence) = best {
                only_sequence = Some(sequence);
            }
        }
        // Apply to `store` first (strict `inbox.state -> store.0` lock order).
        // A queued upload of this `I=` is newer than `stored`, so the cache
        // is left alone. `delete_at` reports whether another placement still
        // needs the stored data for placement-scoped `d=I` / `d=N`.
        let store_has_remaining = if only_sequence.is_some() {
            false
        } else {
            store.delete_at(del, cursor)
        };
        let keep_stored_data = match del.target {
            b'I' if del.id != 0 && del.placement != 0 => {
                store_has_remaining
                    || state.pending.iter().any(|q| {
                        q.identity.id == del.id
                            && q.frame.img.display
                            && q.identity.placement != del.placement
                    })
            }
            b'N' if del.number != 0 && del.placement != 0 => {
                store_has_remaining
                    || state.pending.iter().any(|q| {
                        q.frame.img.number == del.number
                            && q.frame.img.display
                            && q.identity.placement != del.placement
                    })
            }
            _ => false,
        };
        if let Some(in_flight) = state.in_flight.as_mut() {
            let identity = in_flight.identity;
            let sequence = in_flight.sequence;
            if only_sequence.is_some_and(|only| only != sequence) {
                // A newer queued upload is the one `d=n` names.
            } else {
                match classify_frame_delete(
                    identity,
                    in_flight.number,
                    in_flight.display,
                    keep_stored_data,
                    del,
                    cursor,
                    in_flight.direct_span,
                ) {
                    FrameDeleteAction::Cancel => {
                        in_flight.action = Some(InFlightAction::Cancel);
                        remove_latest_if(
                            &mut state.latest,
                            (identity.id != 0).then_some(identity),
                            sequence,
                        );
                    }
                    FrameDeleteAction::SuppressDisplay => {
                        // Never downgrade an existing Cancel.
                        if in_flight.action != Some(InFlightAction::Cancel) {
                            in_flight.action = Some(InFlightAction::SuppressDisplay);
                        }
                    }
                    FrameDeleteAction::Keep => {}
                }
            }
        }
        let mut kept = VecDeque::with_capacity(state.pending.len());
        while let Some(mut queued) = state.pending.pop_front() {
            if only_sequence.is_some_and(|only| only != queued.sequence) {
                kept.push_back(queued);
                continue;
            }
            match classify_frame_delete(
                queued.identity,
                queued.frame.img.number,
                queued.frame.img.display,
                keep_stored_data,
                del,
                cursor,
                FrameSpan::direct(
                    &queued.frame.img,
                    queued.frame.anchor_row,
                    queued.frame.anchor_col,
                ),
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
            direct_span: FrameSpan::direct(
                &queued.frame.img,
                queued.frame.anchor_row,
                queued.frame.anchor_col,
            ),
            action: None,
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
        match state.in_flight.take().and_then(|inf| inf.action) {
            Some(InFlightAction::Cancel) => {
                remove_latest_if(
                    &mut state.latest,
                    queued.replaceable.then_some(queued.identity),
                    queued.sequence,
                );
                return false;
            }
            Some(InFlightAction::SuppressDisplay) => {
                queued.frame.img.display = false;
            }
            None => {}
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
                store.clear_pending_for_upload(clear_id, clear_number);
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
        for (id, number) in self.inbox.submit(frame) {
            self.store.clear_pending_for_upload(id, number);
        }
    }

    /// Apply an `a=p` placement command and report whether the named image is
    /// known, so the reader can send kitty's `OK`/`ENOENT` acknowledgement
    /// and knows whether a repaint is warranted.
    pub fn place(
        &self,
        placement: ImagePlacement,
        anchor_row: i64,
        anchor_col: usize,
    ) -> PlacementOutcome {
        self.inbox
            .place(placement, anchor_row, anchor_col, &self.store)
    }

    #[cfg(test)]
    pub fn delete(&self, del: &ImageDelete) {
        self.delete_covering(del, None);
    }

    pub fn delete_covering(&self, del: &ImageDelete, cursor: Option<DeleteCursor>) {
        self.inbox.delete_at(del, &self.store, cursor);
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
            // protocol type, which declines PNG on purpose. Limits plus an
            // explicit `width * height * 4` check stop a tiny compressed PNG
            // from expanding past the 64 MiB frame cap.
            use image::ImageDecoder as _;
            let max_bytes = tty7_core::core::kitty_graphics::MAX_IMAGE_BYTES;
            let mut reader = image::ImageReader::with_format(
                std::io::Cursor::new(img.data.as_slice()),
                image::ImageFormat::Png,
            );
            let mut limits = image::Limits::default();
            limits.max_alloc = Some(max_bytes as u64);
            let max_dim = (max_bytes / 4) as u32;
            limits.max_image_width = Some(max_dim);
            limits.max_image_height = Some(max_dim);
            reader.limits(limits);
            let decoder = reader.into_decoder().ok()?;
            let (w, h) = decoder.dimensions();
            let nbytes = (w as u64).checked_mul(h as u64)?.checked_mul(4)?;
            if nbytes > max_bytes as u64 {
                return None;
            }
            let dyn_img = image::DynamicImage::from_decoder(decoder).ok()?;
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
            cell_x: 0,
            cell_y: 0,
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
            src_x: 0,
            src_y: 0,
            src_w: 0,
            src_h: 0,
            cell_x: 0,
            cell_y: 0,
            id,
            number: 0,
            placement,
            painted: Arc::new(AtomicBool::new(false)),
        }
    }

    fn direct_place(id: u32, number: u32, placement: u32, cols: u32, rows: u32) -> ImagePlacement {
        ImagePlacement {
            id,
            number,
            placement,
            cols,
            rows,
            unicode_placeholder: false,
            ..Default::default()
        }
    }

    fn virtual_place(id: u32, placement: u32, cols: u32, rows: u32) -> ImagePlacement {
        ImagePlacement {
            id,
            number: 0,
            placement,
            cols,
            rows,
            unicode_placeholder: true,
            ..Default::default()
        }
    }

    fn spawn_blocked_worker(
        store: ImageStore,
        block_once: bool,
    ) -> (
        DecodeWorker,
        Arc<std::sync::Barrier>,
        Arc<std::sync::Barrier>,
    ) {
        let entered = Arc::new(std::sync::Barrier::new(2));
        let release = Arc::new(std::sync::Barrier::new(2));
        let blocked = Arc::new(AtomicBool::new(false));
        let worker = DecodeWorker::spawn_with_decoder(store, || {}, {
            let entered = entered.clone();
            let release = release.clone();
            move |img| {
                if !block_once || !blocked.swap(true, Ordering::SeqCst) {
                    entered.wait();
                    release.wait();
                }
                decode(img)
            }
        });
        (worker, entered, release)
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
        let (retired, live) = store.take_paint_state();
        assert_eq!(live.len(), 1, "still one live placement");
        assert_eq!(retired.len(), 1, "the superseded frame is retired");
        assert!(
            store.take_paint_state().0.is_empty(),
            "draining is one-shot"
        );
    }

    #[test]
    fn deletes_and_clear_retire_render_images() {
        let store = ImageStore::new();
        store.place(placed(1, 0));
        store.place(placed(2, 0));
        for image in store.snapshot().placed {
            assert!(store.claim_for_paint(&image));
        }
        assert!(store.take_paint_state().0.is_empty());
        store.delete(&del(b'i', 1, 0));
        assert_eq!(
            store.take_paint_state().0.len(),
            1,
            "the deleted frame is retired"
        );
        store.clear();
        assert_eq!(
            store.take_paint_state().0.len(),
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
        let (retired, live) = store.take_paint_state();
        assert_eq!(live.len(), 1);
        assert!(
            retired.is_empty(),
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
    /// than the decoder drains) stays bounded to one pending frame before decode
    /// and collapses to a single live placement once drained.
    #[test]
    fn same_id_burst_is_bounded_and_coalesces_to_one_placement() {
        let store = ImageStore::new();
        let (worker, entered, release) = spawn_blocked_worker(store.clone(), true);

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
        assert_eq!(
            store.snapshot().placed.len(),
            1,
            "a same-id burst leaves exactly one live frame"
        );
    }

    #[test]
    fn delete_cancels_in_flight_named_and_anonymous_frames() {
        for (id, delete_cmd, msg) in [
            (
                9,
                delete_id(9),
                "an in-flight frame deleted before decode completed must stay deleted",
            ),
            (
                0,
                del(b'A', 0, 0),
                "delete-all must cancel anonymous in-flight frames too",
            ),
        ] {
            let store = ImageStore::new();
            let (worker, entered, release) = spawn_blocked_worker(store.clone(), false);

            worker.submit(frame(id));
            entered.wait();
            worker.delete(&delete_cmd);
            release.wait();
            drop(worker);

            assert!(store.snapshot().placed.is_empty(), "{msg}");
        }
    }

    #[test]
    fn retransmit_after_delete_wins_over_the_old_in_flight_frame() {
        let store = ImageStore::new();
        let (worker, entered, release) = spawn_blocked_worker(store.clone(), true);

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
        assert!(
            store
                .place_from_command(direct_place(42, 0, 3, 12, 6), 10, 4)
                .visible
        );
        let snap = store.snapshot();
        assert_eq!(snap.placed.len(), 1);
        assert_eq!(
            (
                snap.placed[0].id,
                snap.placed[0].placement,
                snap.placed[0].anchor_row,
                snap.placed[0].anchor_col,
                snap.placed[0].cols,
                snap.placed[0].rows,
            ),
            (42, 3, 10, 4, 12, 6)
        );
    }

    #[test]
    fn direct_place_arriving_before_transmit_decode_materializes_on_completion() {
        let store = ImageStore::new();
        let (worker, entered, release) = spawn_blocked_worker(store.clone(), false);

        worker.submit(transmit_frame(55));
        entered.wait();
        // `a=p` arrives while `a=t` is still decoding on the worker thread.
        assert!(!worker.place(direct_place(55, 0, 2, 8, 4), 7, 3).visible);
        assert!(store.snapshot().placed.is_empty());

        release.wait();
        drop(worker);

        let snap = store.snapshot();
        assert_eq!(snap.placed.len(), 1);
        assert_eq!(
            (
                snap.placed[0].id,
                snap.placed[0].placement,
                snap.placed[0].anchor_row,
                snap.placed[0].anchor_col,
                snap.placed[0].cols,
                snap.placed[0].rows,
            ),
            (55, 2, 7, 3, 8, 4)
        );
    }

    #[test]
    fn direct_place_waits_for_in_flight_reupload_instead_of_binding_stale_cache() {
        let store = ImageStore::new();
        // Seed cache with red pixels for id 5.
        let v1_decoded = decode(&mut red_pixel()).unwrap();
        store.insert_image(transmit_frame(5), v1_decoded);

        // Start an in-flight re-upload of id 5 with green pixels (RGBA [0, 255, 0, 255]).
        let (worker, entered, release) = spawn_blocked_worker(store.clone(), false);
        let mut v2 = transmit_frame(5);
        v2.img.data = vec![0x00, 0xff, 0x00, 0xff];
        worker.submit(v2);
        entered.wait();

        // `a=p, U=0, i=5` arrives while v2 is still decoding: must queue for v2,
        // NOT immediately place stale v1.
        assert!(!worker.place(direct_place(5, 0, 1, 4, 2), 3, 1).visible);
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

        assert!(
            store
                .place_from_command(virtual_place(100, 11, 20, 10), 0, 0)
                .visible
        );
        let (data, dims) = store
            .claim_placeholder_if(100, 11, Some)
            .expect("virtual placement (100, 11) should resolve");
        assert_eq!(
            dims,
            PlaceholderDims {
                width_px: 1,
                height_px: 1,
                cols: 20,
                rows: 10,
            }
        );

        // snacks.nvim hides preview using lowercase `d=i`: placement goes away,
        // cached image MUST stay intact and NOT be retired.
        store.delete(&del(b'i', 100, 0));
        assert!(store.take_paint_state().0.is_empty());
        assert!(store.claim_placeholder_if(100, 11, Some).is_none());
        assert!(
            store.snapshot().stored(100).is_some(),
            "lowercase d=i must keep stored"
        );

        // Later re-display with only `a=p` works without re-transmitting.
        assert!(
            store
                .place_from_command(virtual_place(100, 12, 30, 15), 0, 0)
                .visible
        );
        let (_, dims) = store
            .claim_placeholder_if(100, 12, Some)
            .expect("re-displayed placement (100, 12) should resolve");
        assert_eq!((dims.cols, dims.rows), (30, 15));

        // Uppercase `d=I` frees cached image and retires the painted RenderImage once.
        store.delete(&del(b'I', 100, 0));
        assert!(store.snapshot().stored(100).is_none());
        let (retired, _) = store.take_paint_state();
        assert_eq!(retired.len(), 1);
        assert!(Arc::ptr_eq(&retired[0], &data));
        assert!(store.take_paint_state().0.is_empty());
    }

    #[test]
    fn delete_by_id_and_placement_only_deletes_matching_placement() {
        let store = ImageStore::new();
        let decoded = decode(&mut red_pixel()).unwrap();
        store.insert_image(transmit_frame(20), decoded);
        store.place_from_command(direct_place(20, 0, 1, 4, 2), 0, 0);
        store.place_from_command(direct_place(20, 0, 2, 4, 2), 5, 0);

        // Delete only placement 1 with lowercase d=i.
        store.delete(&del(b'i', 20, 1));
        let snap = store.snapshot();
        assert_eq!(snap.placed.len(), 1);
        assert_eq!(snap.placed[0].placement, 2);
        assert!(snap.stored(20).is_some());

        // Uppercase d=I scoped to placement 1 keeps stored while placement 2 survives.
        assert!(store.delete(&del(b'I', 20, 1)));
        assert!(store.snapshot().stored(20).is_some());

        // Uppercase d=I scoped to the last remaining placement (2) frees stored too.
        assert!(!store.delete(&del(b'I', 20, 2)));
        let snap = store.snapshot();
        assert!(snap.placed.is_empty());
        assert!(snap.stored(20).is_none());
    }

    #[test]
    fn delete_by_id_with_placement_downgrades_in_flight_when_other_placement_survives() {
        let store = ImageStore::new();
        // Register virtual placement `(5, 2)` ahead of time.
        store.place_from_command(virtual_place(5, 2, 10, 5), 0, 0);

        let (worker, entered, release) = spawn_blocked_worker(store.clone(), false);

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
        let (worker, entered, release) = spawn_blocked_worker(store.clone(), false);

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
        store.place_from_command(direct_place(0, 77, 2, 4, 2), 5, 0);

        // Lowercase `d=n, I=77, p=1` removes only placement 1 and keeps stored.
        store.delete(&ImageDelete {
            number: 77,
            placement: 1,
            ..del(b'n', 0, 0)
        });
        let snap = store.snapshot();
        assert_eq!(snap.placed.len(), 1);
        assert_eq!(snap.placed[0].placement, 2);
        assert!(snap.stored(10).is_some());

        // Uppercase `d=N, I=77, p=2` deletes last placement and frees stored.
        assert!(!store.delete(&ImageDelete {
            number: 77,
            placement: 2,
            ..del(b'N', 0, 0)
        }));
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
        store.place_from_command(virtual_place(1, 1, 2, 2), 0, 0);

        // Now place by `I=99` (`id == 0`): must pick most recently uploaded (#2).
        assert!(
            store
                .place_from_command(direct_place(0, 99, 5, 2, 2), 0, 0)
                .visible
        );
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
            store.take_paint_state().0.is_empty(),
            "must not retire while stored still holds the RenderImage"
        );

        // Uppercase `d=I` drops `stored[7]`; now zero references remain → retire once.
        store.delete(&del(b'I', 7, 0));
        assert_eq!(store.take_paint_state().0.len(), 1);
        assert!(store.take_paint_state().0.is_empty());
    }

    #[test]
    fn lowercase_delete_does_not_cancel_in_flight_transmit_only_upload() {
        let store = ImageStore::new();
        let (worker, entered, release) = spawn_blocked_worker(store.clone(), false);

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
        let store = ImageStore::new();
        let entered = Arc::new(std::sync::Barrier::new(2));
        let release = Arc::new(std::sync::Barrier::new(2));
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
        assert!(!worker.place(direct_place(66, 0, 1, 4, 2), 9, 1).visible);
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
        // Register virtual placements for both (touching 2 then 1 so 2 is LRU)
        // and mark both painted via the real placeholder paint path.
        store.place_from_command(virtual_place(2, 1, 2, 2), 0, 0);
        store.place_from_command(virtual_place(1, 1, 2, 2), 0, 0);
        let (img2_data, _) = store.claim_placeholder_if(2, 1, Some).unwrap();
        assert!(store.claim_placeholder_if(1, 1, Some).is_some());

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
        let (retired, _) = store.take_paint_state();
        assert_eq!(retired.len(), 1, "evicted painted image 2 is retired");
        assert!(Arc::ptr_eq(&retired[0], &img2_data));
    }

    #[test]
    fn virtual_placements_are_strictly_bounded_for_live_images() {
        let store = ImageStore::with_virtual_placement_cap(3);
        let decoded = decode(&mut red_pixel()).unwrap();
        store.insert_image(transmit_frame(1), decoded);

        for p in 1..=5 {
            store.place_from_command(virtual_place(1, p, p, p), 0, 0);
        }

        let snap = store.snapshot();
        assert!(snap.virtual_placement(1, 1).is_none());
        assert!(snap.virtual_placement(1, 2).is_none());
        assert!(snap.virtual_placement(1, 3).is_some());
        assert!(snap.virtual_placement(1, 4).is_some());
        assert!(snap.virtual_placement(1, 5).is_some());
    }

    #[test]
    fn take_paint_state_and_claim_placeholder_if_resolve_and_track_painted() {
        let store = ImageStore::new();
        let decoded = decode(&mut red_pixel()).unwrap();
        store.insert_image(transmit_frame(10), decoded);
        store.place_from_command(virtual_place(10, 3, 8, 4), 0, 0);

        let (retired, placed) = store.take_paint_state();
        assert!(retired.is_empty());
        assert!(placed.is_empty());

        // Returning None from layout must not mark the image as painted.
        let skipped = store.claim_placeholder_if(10, 3, |_| None::<()>);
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
        let (data, dims) = store
            .claim_placeholder_if(10, 0, Some)
            .expect("unique virtual placement should resolve");
        assert_eq!(
            dims,
            PlaceholderDims {
                width_px: 1,
                height_px: 1,
                cols: 8,
                rows: 4,
            }
        );
        assert!(
            store
                .snapshot()
                .stored(10)
                .unwrap()
                .painted
                .load(Ordering::Acquire)
        );

        // Adding a second virtual placement makes placement_id == 0 ambiguous (`None`),
        // while explicit placement ids still resolve.
        store.place_from_command(virtual_place(10, 4, 12, 6), 0, 0);
        assert!(store.claim_placeholder_if(10, 0, Some).is_none());
        let (_, dims4) = store
            .claim_placeholder_if(10, 4, Some)
            .expect("explicit placement id 4 should still resolve");
        assert_eq!((dims4.cols, dims4.rows), (12, 6));

        // Freeing the stored image now retires the painted RenderImage.
        store.delete(&del(b'I', 10, 0));
        let (retired, placed) = store.take_paint_state();
        assert!(placed.is_empty());
        assert_eq!(retired.len(), 1);
        assert!(Arc::ptr_eq(&retired[0], &data));
    }

    #[test]
    fn direct_placement_preserves_crop_and_offset_both_pending_and_immediate() {
        let store = ImageStore::new();
        let slice1 = ImagePlacement {
            id: 7,
            placement: 101,
            cols: 66,
            rows: 1,
            src_x: 4,
            src_y: 22,
            src_w: 615,
            src_h: 22,
            cell_x: 2,
            cell_y: 3,
            ..Default::default()
        };
        let slice2 = ImagePlacement {
            placement: 102,
            src_y: 44,
            ..slice1
        };

        // Slice 1 arrives before decode finishes (`pending_placements`).
        assert!(!store.place_from_command(slice1, 8, 112).visible);
        let decoded = decode(&mut red_pixel()).unwrap();
        store.insert_image(transmit_frame(7), decoded);
        // Slice 2 arrives after decode finishes (immediate path).
        assert!(store.place_from_command(slice2, 9, 112).visible);

        let (_, placed) = store.take_paint_state();
        assert_eq!(placed.len(), 2);
        for (got, want, row) in [(&placed[0], slice1, 8), (&placed[1], slice2, 9)] {
            assert_eq!((got.anchor_row, got.anchor_col), (row, 112));
            assert_eq!((got.cols, got.rows), (want.cols, want.rows));
            assert_eq!(
                (got.src_x, got.src_y, got.src_w, got.src_h),
                (want.src_x, want.src_y, want.src_w, want.src_h)
            );
            assert_eq!((got.cell_x, got.cell_y), (want.cell_x, want.cell_y));
        }
    }

    #[test]
    fn shared_slices_count_once_and_distinct_images_stay_inside_the_byte_budget() {
        let store = ImageStore::with_stored_budget(8);
        let decoded = decode(&mut red_pixel()).unwrap();
        let arc = decoded.0.clone();
        store.insert_image(transmit_frame(1), decoded);
        for placement in 1..=5 {
            assert!(
                store
                    .place_from_command(direct_place(1, 0, placement, 1, 1), placement as i64, 0)
                    .visible
            );
        }
        assert_eq!(store.snapshot().placed.len(), 5, "slices share one texture");

        store.insert_image(transmit_frame(2), decode(&mut red_pixel()).unwrap());
        store.place_from_command(direct_place(2, 0, 1, 1, 1), 0, 0);
        // 4 + 4 == budget. A third distinct texture must evict the oldest, and
        // its placements with it, so the Arc can drop.
        store.claim_for_paint(&store.snapshot().placed[0]);
        store.insert_image(transmit_frame(3), decode(&mut red_pixel()).unwrap());
        let snap = store.snapshot();
        assert!(
            snap.stored(1).is_none(),
            "the oldest stored image is evicted"
        );
        assert!(snap.placed.iter().all(|p| p.id != 1));
        assert!(snap.stored(2).is_some() && snap.stored(3).is_some());
        let (retired, _) = store.take_paint_state();
        assert!(
            retired.iter().any(|img| Arc::ptr_eq(img, &arc)),
            "the evicted texture is handed to the atlas"
        );

        let anon = ImageStore::with_stored_budget(8);
        for n in 0..3 {
            let mut frame = frame(0);
            frame.img.id = 0;
            frame.anchor_row = n;
            anon.insert_image(frame, decode(&mut red_pixel()).unwrap());
        }
        assert!(
            anon.snapshot().placed.len() <= 2,
            "anonymous a=T frames are evicted by the same byte budget"
        );
    }

    #[test]
    fn anonymous_frames_evict_older_anonymous_placements_before_named_images() {
        let store = ImageStore::with_stored_budget(8);
        store.insert_image(transmit_frame(1), decode(&mut red_pixel()).unwrap());
        let mut first = frame(0);
        first.anchor_row = 1;
        store.insert_image(first, decode(&mut red_pixel()).unwrap());
        let mut second = frame(0);
        second.anchor_row = 2;
        store.insert_image(second, decode(&mut red_pixel()).unwrap());

        let snap = store.snapshot();
        assert!(
            snap.stored(1).is_some(),
            "an anonymous a=T must not evict a named image"
        );
        assert_eq!(snap.placed.len(), 1);
        assert_eq!(
            snap.placed[0].anchor_row, 2,
            "the older anonymous frame goes first"
        );

        // An 8-byte named image already fills the budget. The 4-byte anonymous
        // frame just inserted has no older anonymous placement to drop, so the
        // named image is the one that goes and the new frame stays visible.
        let mut named = transmit_frame(1);
        named.img.width = 2;
        named.img.data = vec![0xff; 8];
        let decoded = decode(&mut named.img.clone()).unwrap();
        let full = ImageStore::with_stored_budget(8);
        full.insert_image(named, decoded);
        full.insert_image(frame(0), decode(&mut red_pixel()).unwrap());
        let snap = full.snapshot();
        assert!(snap.stored(1).is_none(), "the named image is evicted");
        assert_eq!(snap.placed.len(), 1);
        assert_eq!(snap.placed[0].id, 0);
    }

    #[test]
    fn reupload_clears_previous_placements_of_that_id() {
        let store = ImageStore::new();
        let mut shown = frame(4);
        shown.img.display = true;
        shown.img.placement = 1;
        store.insert_image(shown, decode(&mut red_pixel()).unwrap());
        assert!(
            store
                .place_from_command(direct_place(4, 0, 2, 3, 2), 1, 1)
                .visible
        );
        assert!(
            store
                .place_from_command(virtual_place(4, 9, 2, 2), 0, 0)
                .visible
        );
        assert!(store.snapshot().placed.len() >= 2);
        assert!(store.snapshot().virtual_placement(4, 9).is_some());

        let mut again = transmit_frame(4);
        again.img.display = true;
        again.img.placement = 7;
        store.insert_image(again, decode(&mut red_pixel()).unwrap());
        let snap = store.snapshot();
        assert!(snap.placed.iter().all(|p| p.placement == 7));
        assert!(snap.virtual_placement(4, 9).is_none());
        assert!(snap.stored(4).is_some());
    }

    #[test]
    fn delete_by_number_removes_only_the_newest_upload() {
        let store = ImageStore::new();
        let mut older = frame(1);
        older.img.number = 5;
        older.img.display = true;
        store.insert_image(older, decode(&mut red_pixel()).unwrap());
        let mut newer = frame(2);
        newer.img.number = 5;
        newer.img.display = true;
        store.insert_image(newer, decode(&mut red_pixel()).unwrap());
        assert_eq!(store.snapshot().placed.len(), 2);

        store.delete(&del_number(b'n', 5));
        let snap = store.snapshot();
        assert!(snap.placed.iter().all(|p| p.id == 1));
        assert!(snap.stored(2).is_some(), "lowercase keeps the cached image");
        assert!(snap.stored(1).is_some());

        store.delete(&del_number(b'N', 5));
        let snap = store.snapshot();
        assert!(snap.stored(2).is_none());
        assert!(snap.stored(1).is_some());
        assert!(snap.placed.iter().all(|p| p.id == 1));
    }

    fn del_number(target: u8, number: u32) -> ImageDelete {
        ImageDelete {
            target,
            id: 0,
            number,
            placement: 0,
            cell_x: 0,
            cell_y: 0,
        }
    }

    #[test]
    fn delete_p_removes_placements_covering_the_cell() {
        let store = ImageStore::new();
        let mut shown = frame(8);
        shown.img.display = true;
        shown.img.placement = 1;
        shown.anchor_row = 4;
        shown.anchor_col = 2;
        shown.img.cols = 2;
        shown.img.rows = 2;
        store.insert_image(shown, decode(&mut red_pixel()).unwrap());
        assert!(
            store
                .place_from_command(direct_place(8, 0, 2, 1, 1), 20, 0)
                .visible
        );

        let cursor = DeleteCursor {
            abs_row: 4,
            col: 3,
            screen_origin: 0,
        };
        store.delete_at(&del(b'p', 0, 0), Some(cursor));
        let snap = store.snapshot();
        assert!(snap.placed.iter().all(|p| p.anchor_row == 20));
        assert!(snap.stored(8).is_some(), "lowercase keeps the image");

        store.delete_at(
            &ImageDelete {
                cell_x: 1,
                cell_y: 21,
                ..del(b'P', 0, 0)
            },
            Some(DeleteCursor {
                abs_row: 0,
                col: 0,
                screen_origin: 0,
            }),
        );
        let snap = store.snapshot();
        assert!(snap.placed.is_empty());
        assert!(
            snap.stored(8).is_none(),
            "uppercase frees an image with no placements"
        );
    }

    #[test]
    fn delete_p_cancels_a_queued_frame_covering_the_cell() {
        let store = ImageStore::new();
        let (worker, entered, release) = spawn_blocked_worker(store.clone(), true);
        worker.submit(transmit_frame(1));
        entered.wait();

        let mut covering = frame(4);
        covering.img.display = true;
        covering.img.cols = 2;
        covering.img.rows = 2;
        covering.anchor_row = 10;
        covering.anchor_col = 5;
        worker.submit(covering);

        let mut elsewhere = frame(5);
        elsewhere.img.display = true;
        elsewhere.anchor_row = 30;
        elsewhere.anchor_col = 0;
        worker.submit(elsewhere);

        worker.delete_covering(
            &del(b'p', 0, 0),
            Some(DeleteCursor {
                abs_row: 11,
                col: 6,
                screen_origin: 0,
            }),
        );
        release.wait();
        drop(worker);

        let snap = store.snapshot();
        assert!(
            snap.placed.iter().all(|p| p.id != 4),
            "a queued frame covering the cell must not place after decode"
        );
        assert!(
            snap.placed.iter().any(|p| p.id == 5),
            "a queued frame outside the cell still places"
        );
    }

    #[test]
    fn delete_p_does_not_cancel_in_flight_transmit_or_placeholder() {
        let store = ImageStore::new();
        let (worker, entered, release) = spawn_blocked_worker(store.clone(), true);
        let mut transmit = transmit_frame(3);
        transmit.anchor_row = 1;
        transmit.anchor_col = 1;
        transmit.img.cols = 2;
        transmit.img.rows = 2;
        worker.submit(transmit);
        entered.wait();

        let mut unicode = frame(4);
        unicode.img.unicode_placeholder = true;
        unicode.anchor_row = 1;
        unicode.anchor_col = 1;
        unicode.img.cols = 2;
        unicode.img.rows = 2;
        worker.submit(unicode);

        worker.delete_covering(
            &del(b'P', 0, 0),
            Some(DeleteCursor {
                abs_row: 1,
                col: 1,
                screen_origin: 0,
            }),
        );
        release.wait();
        drop(worker);

        let snap = store.snapshot();
        assert!(
            snap.stored(3).is_some(),
            "an in-flight a=t does not cover a cell"
        );
        assert!(
            snap.stored(4).is_some() && snap.virtual_placement(4, 0).is_some(),
            "an in-flight U=1 is not a direct placement"
        );
    }

    #[test]
    fn delete_by_number_does_not_skip_a_newer_queued_frame_with_another_placement() {
        let store = ImageStore::new();
        let mut older = frame(1);
        older.img.number = 5;
        older.img.display = true;
        older.img.placement = 1;
        store.insert_image(older, decode(&mut red_pixel()).unwrap());

        let (worker, entered, release) = spawn_blocked_worker(store.clone(), true);
        worker.submit(transmit_frame(9));
        entered.wait();

        let mut matching_but_older = frame(3);
        matching_but_older.img.number = 5;
        matching_but_older.img.display = true;
        matching_but_older.img.placement = 1;
        worker.submit(matching_but_older);

        let mut newest = frame(2);
        newest.img.number = 5;
        newest.img.display = true;
        newest.img.placement = 2;
        worker.submit(newest);

        worker.delete(&ImageDelete {
            number: 5,
            placement: 1,
            ..del(b'N', 0, 0)
        });
        release.wait();
        drop(worker);

        let snap = store.snapshot();
        assert!(
            snap.stored(1).is_some(),
            "a mismatched newest upload must not fall through onto the older image"
        );
        assert!(snap.placed.iter().any(|p| p.id == 1));
        assert!(
            snap.placed.iter().any(|p| p.id == 3),
            "an older queued upload of the same I= is not what d=n names"
        );
        assert!(
            snap.placed.iter().any(|p| p.id == 2),
            "the newest upload's placement does not match p=, so it stays"
        );
    }

    #[test]
    fn virtual_place_waits_for_an_in_flight_decode() {
        let store = ImageStore::new();
        let (worker, entered, release) = spawn_blocked_worker(store.clone(), false);
        let mut upload = transmit_frame(0);
        upload.img.number = 12;
        worker.submit(upload);
        entered.wait();
        assert!(
            !worker
                .place(
                    ImagePlacement {
                        number: 12,
                        ..virtual_place(0, 3, 4, 2)
                    },
                    0,
                    0
                )
                .visible
        );
        assert!(store.snapshot().virtual_placement(0, 3).is_none());
        release.wait();
        drop(worker);
        let snap = store.snapshot();
        let id = snap
            .stored
            .values()
            .find(|s| s.number == 12)
            .map(|s| s.id)
            .expect("the numbered image is stored");
        assert!(snap.virtual_placement(id, 3).is_some());
    }

    #[test]
    fn dropping_a_queued_upload_clears_its_pending_placements() {
        let store = ImageStore::new();
        // Block only the first decode. Later frames must run to completion when
        // the worker is dropped, or `drop` waits forever on the next barrier.
        let (worker, entered, release) = spawn_blocked_worker(store.clone(), true);
        worker.submit(transmit_frame(1));
        entered.wait();
        worker.submit(transmit_frame(2));
        assert!(!worker.place(direct_place(2, 0, 1, 2, 2), 3, 4).visible);
        assert!(!worker.place(virtual_place(2, 1, 2, 2), 0, 0).visible);
        for id in 3..70 {
            worker.submit(transmit_frame(id));
        }
        release.wait();
        drop(worker);
        let snap = store.snapshot();
        assert!(
            snap.placed.iter().all(|p| p.id != 2),
            "the evicted queue head must not place after decode"
        );
        assert!(snap.virtual_placement(2, 1).is_none());
    }

    #[test]
    fn claim_for_paint_batch_marks_live_slices_in_one_pass() {
        let store = ImageStore::new();
        store.insert_image(frame(1), decode(&mut red_pixel()).unwrap());
        store.insert_image(frame(2), decode(&mut red_pixel()).unwrap());
        let placed = store.snapshot().placed;
        assert_eq!(placed.len(), 2);
        let stale = placed[0].clone();
        store.delete(&del(b'i', 1, 0));
        let live = store.snapshot().placed;
        let batch = [stale, live[0].clone()];
        let claimed = store.claim_for_paint_batch(batch.iter());
        assert_eq!(claimed, vec![false, true]);
        assert!(!batch[0].painted.load(Ordering::Acquire));
        assert!(batch[1].painted.load(Ordering::Acquire));
    }

    #[test]
    fn png_decode_honors_the_allocation_ceiling() {
        let rgba = image::RgbaImage::from_pixel(1, 1, image::Rgba([255, 0, 0, 255]));
        let mut png = Vec::new();
        image::DynamicImage::ImageRgba8(rgba)
            .write_to(&mut std::io::Cursor::new(&mut png), image::ImageFormat::Png)
            .unwrap();
        let mut img = red_pixel();
        img.format = WireFormat::Png;
        img.data = png;
        img.width = 0;
        img.height = 0;
        let decoded = decode(&mut img).unwrap();
        assert_eq!((decoded.1, decoded.2), (1, 1));

        img.data = png_ihdr(100_000, 100_000);
        assert!(decode(&mut img).is_none(), "a huge PNG must not decode");
    }

    fn png_ihdr(width: u32, height: u32) -> Vec<u8> {
        fn crc32(data: &[u8]) -> u32 {
            let mut crc = 0xFFFF_FFFFu32;
            for &byte in data {
                crc ^= u32::from(byte);
                for _ in 0..8 {
                    let mask = (crc & 1).wrapping_neg();
                    crc = (crc >> 1) ^ (0xEDB8_8320 & mask);
                }
            }
            !crc
        }
        fn chunk(tag: &[u8; 4], data: &[u8]) -> Vec<u8> {
            let mut out = Vec::new();
            out.extend_from_slice(&(data.len() as u32).to_be_bytes());
            out.extend_from_slice(tag);
            out.extend_from_slice(data);
            let mut signed = tag.to_vec();
            signed.extend_from_slice(data);
            out.extend_from_slice(&crc32(&signed).to_be_bytes());
            out
        }
        let mut ihdr = Vec::new();
        ihdr.extend_from_slice(&width.to_be_bytes());
        ihdr.extend_from_slice(&height.to_be_bytes());
        ihdr.extend_from_slice(&[8, 6, 0, 0, 0]);
        let mut png = vec![0x89, b'P', b'N', b'G', b'\r', b'\n', 0x1a, b'\n'];
        png.extend(chunk(b"IHDR", &ihdr));
        png.extend(chunk(b"IEND", &[]));
        png
    }

    #[test]
    fn placement_outcome_reports_whether_the_sender_gets_ok_or_enoent() {
        let store = ImageStore::new();
        // A known image: visible placement and an OK answer.
        store.insert_image(transmit_frame(7), decode(&mut red_pixel()).unwrap());
        assert_eq!(
            store.place_from_command(direct_place(7, 0, 1, 2, 1), 0, 0),
            PlacementOutcome {
                visible: true,
                present: true,
            }
        );
        // Nothing names id 9: queued for a future upload, but ENOENT for now.
        assert_eq!(
            store.place_from_command(direct_place(9, 0, 1, 2, 1), 0, 0),
            PlacementOutcome {
                visible: false,
                present: false,
            }
        );
        // A `U=1` placement for an unknown id still registers (the store stays
        // lenient for placeholders), but the acknowledgement says ENOENT.
        assert_eq!(
            store.place_from_command(virtual_place(9, 1, 2, 2), 0, 0),
            PlacementOutcome {
                visible: true,
                present: false,
            }
        );
        // An upload still decoding counts as present: the sender gets OK.
        let (worker, entered, release) = spawn_blocked_worker(store.clone(), false);
        worker.submit(transmit_frame(55));
        entered.wait();
        assert_eq!(
            worker.place(direct_place(55, 0, 2, 2, 1), 0, 0),
            PlacementOutcome {
                visible: false,
                present: true,
            }
        );
        release.wait();
        drop(worker);
    }
}
