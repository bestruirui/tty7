//! Client-side kitty-graphics image store (issue #213).
//!
//! The daemon lifts image transmissions out of the PTY byte stream and forwards
//! them through gRPC image events. This module
//! decodes each frame into a GPUI [`RenderImage`], anchors it to the grid cell the
//! cursor sat on when the command arrived, and hands the placed images to the
//! paint path so the element can blit them over the character grid.
//!
//! # Why anchor by absolute row
//!
//! An image's position has to survive scrolling. A kitty image is placed at the
//! cursor cell as it stood when its command appeared in the stream; once recorded,
//! the grid keeps scrolling under it. We store the row as an absolute index from
//! the top of scrollback (`history_size - display_offset + cursor_line`) and
//! convert back to a screen row at paint time (`anchor_row - history_size +
//! display_offset`, the inverse conversion). Below the scrollback limit — where a
//! pane spends most of its life — this is exact; past it the anchor drifts by the
//! (unobservable) discard count, and a browser that redraws every frame corrects
//! it on the next transmit anyway.
//!
//! The anchor is read off whichever grid is active, and the alt screen has no
//! history of its own — so an image placed there records a small absolute row
//! that resolves against the primary grid once the app exits. A sender that
//! deletes its own images on the way out (the normal case) is unaffected; one
//! that dies without an `a=d` can leave a frame anchored over the primary
//! screen. Modelling that properly wants a per-screen store rather than one
//! keyed on the displayed grid.
//!
//! GPUI's sprite atlas expects **BGRA** pixels (it swaps R↔B when caching an
//! `image` crate `RgbaImage` — see `gpui::img`), so [`decode`] does the swap once
//! at ingest; the placed [`RenderImage`] is uploaded verbatim thereafter.

use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};

use gpui::RenderImage;
use image::{Frame, RgbaImage};
use smallvec::SmallVec;

use tty7_client::v1::{
    ImageFormat as WireFormat, ImageSelector as ImageDelete, TerminalImage as Image,
};

/// One image placed on the grid, ready to blit.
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
    /// The kitty image id (`i=`) and placement id (`p=`), for targeted deletes.
    /// `id == 0` is an anonymous image, removable only by a delete-all.
    pub id: u32,
    pub placement: u32,
    /// Set immediately before the paint path hands this frame to GPUI. Frames
    /// replaced before their first paint have no atlas allocation to evict and
    /// can release their pixel buffer immediately.
    pub painted: Arc<AtomicBool>,
}

/// A pane's placed images plus the retired render images awaiting atlas
/// eviction, shared between the reader thread (writer) and the paint path
/// (reader).
///
/// `retired` is the other half of the fix for a browser that repaints at 60fps:
/// each transmitted frame becomes a fresh [`RenderImage`] with a new atlas id,
/// so the *previous* frame's GPU tile has to be dropped or the sprite atlas
/// grows without bound (see [`take_retired`](ImageStore::take_retired)). The
/// reader can't touch the atlas — that needs `&mut Window` — so it parks the
/// superseded `Arc`s here and the paint path drains and drops them.
#[derive(Default)]
struct StoreInner {
    placed: Vec<PlacedImage>,
    retired: Vec<Arc<RenderImage>>,
}

/// A pane's placed images, shared between the reader thread (writer) and the
/// paint path (reader).
#[derive(Clone, Default)]
pub struct ImageStore(Arc<Mutex<StoreInner>>);

/// Cap on placed images retained at once. A browser deletes-then-transmits every
/// frame, so the live set is tiny; this only bounds a sender that transmits
/// without ever deleting, dropping the oldest rather than growing without limit.
const MAX_IMAGES: usize = 256;

impl ImageStore {
    pub fn new() -> Self {
        Self::default()
    }

    /// Place a freshly received image at (`anchor_row`, `anchor_col`). A new
    /// transmission with the same identity as an existing one replaces it in
    /// place (kitty reuses an id to update an image); otherwise it is appended.
    /// The replaced frame's render image is retired for atlas eviction.
    pub fn place(&self, img: PlacedImage) {
        let Ok(mut inner) = self.0.lock() else { return };
        let StoreInner { placed, retired } = &mut *inner;
        // Same (id, placement) → replace. An anonymous image (id 0) never
        // matches, so each anonymous transmit is a distinct placement.
        if img.id != 0 {
            placed.retain(|p| {
                let same = p.id == img.id && p.placement == img.placement;
                if same {
                    retire_if_painted(p, retired);
                }
                !same
            });
        }
        placed.push(img);
        let overflow = placed.len().saturating_sub(MAX_IMAGES);
        if overflow > 0 {
            for p in placed.drain(..overflow) {
                retire_if_painted(&p, retired);
            }
        }
    }

    /// Apply a delete selector. Only the targets a sender tty7 faces actually
    /// uses are honored (all / by id / by placement); richer kitty selectors
    /// (by cell, by z-index, by number) are left in place rather than guessed.
    /// Removed frames' render images are retired for atlas eviction.
    pub fn delete(&self, del: &ImageDelete) {
        let Ok(mut inner) = self.0.lock() else { return };
        let retire = |p: &PlacedImage, keep: bool, retired: &mut Vec<Arc<RenderImage>>| {
            if !keep {
                retire_if_painted(p, retired);
            }
            keep
        };
        let StoreInner { placed, retired } = &mut *inner;
        match del.target.unwrap() as u8 {
            // All visible placements. Case only governs whether kitty also frees
            // the image data; the client frees unconditionally, so both clear.
            b'a' | b'A' => {
                for p in placed.drain(..) {
                    retire_if_painted(&p, retired);
                }
            }
            // By image id.
            b'i' | b'I' => placed.retain(|p| retire(p, p.id != del.id, retired)),
            // By placement id (scoped to its image when an id is also given).
            b'p' | b'P' => placed.retain(|p| {
                let keep = p.placement != del.placement || (del.id != 0 && p.id != del.id);
                retire(p, keep, retired)
            }),
            // A selector we don't model: leave the store untouched.
            _ => {}
        }
    }

    /// Snapshot the placed images for a paint pass. Cheap: the live set is small
    /// and `PlacedImage` is a handful of fields plus an `Arc` clone.
    pub fn snapshot(&self) -> Vec<PlacedImage> {
        self.0.lock().map(|s| s.placed.clone()).unwrap_or_default()
    }

    /// Claim one still-current placement immediately before painting it.
    ///
    /// The store lock closes the race with replacement: once this returns true,
    /// a replacing frame must retire the old atlas image. If the snapshot is
    /// already stale, it is not painted and needs no later atlas cleanup.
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

    /// Take the render images retired since the last call, for the paint path to
    /// evict from the sprite atlas (`Window::drop_image`). Draining here — the
    /// one place with `&mut Window` — is what stops a 60fps re-transmitting
    /// sender from leaking a GPU tile per frame and dragging the compositor down.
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
                for placed in inner.placed.drain(..) {
                    if placed.painted.load(Ordering::Acquire) {
                        images.push(placed.data);
                    }
                }
                images
            })
            .unwrap_or_default()
    }

    /// Drop everything (the grid was cleared, so every anchor is meaningless).
    /// Placed frames are retired so their atlas tiles are still evicted.
    pub fn clear(&self) {
        if let Ok(mut inner) = self.0.lock() {
            let StoreInner { placed, retired } = &mut *inner;
            for p in placed.drain(..) {
                retire_if_painted(&p, retired);
            }
        }
    }
}

fn retire_if_painted(img: &PlacedImage, retired: &mut Vec<Arc<RenderImage>>) {
    if img.painted.load(Ordering::Acquire) {
        retired.push(img.data.clone());
    }
}

fn rgba(img: &mut Image) -> Option<Vec<u8>> {
    let mut data = std::mem::take(&mut img.data);
    if img.compressed {
        data = miniz_oxide::inflate::decompress_to_vec_zlib_with_limit(&data, 64 * 1024 * 1024)
            .ok()?;
    }
    if img.format == Some(WireFormat::Rgb as i32) {
        Some(
            data.chunks_exact(3)
                .flat_map(|pixel| [pixel[0], pixel[1], pixel[2], 255])
                .collect(),
        )
    } else {
        Some(data)
    }
}

pub fn decode(img: &mut Image) -> Option<(Arc<RenderImage>, u32, u32)> {
    let (src_w, src_h) = (img.width.unwrap(), img.height.unwrap());
    let (mut rgba, w, h) = match WireFormat::try_from(img.format.unwrap()).unwrap() {
        WireFormat::Unspecified => return None,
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
            let rgba = rgba(img)?;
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
    for px in rgba.chunks_exact_mut(4) {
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
            width: Some(1),
            height: Some(1),
            cols: 0,
            rows: 0,
            data: vec![0xff, 0x00, 0x00, 0xff],
            format: Some(WireFormat::Rgba as i32),
            compressed: false,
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
            store.snapshot().len(),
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
            store.snapshot().len(),
            2,
            "id 0 is a fresh placement each time"
        );
    }

    #[test]
    fn delete_all_clears_everything() {
        let store = ImageStore::new();
        store.place(placed(1, 0));
        store.place(placed(2, 0));
        store.delete(&ImageDelete {
            target: Some(b'A' as u32),
            id: 0,
            placement: 0,
        });
        assert!(store.snapshot().is_empty());
    }

    #[test]
    fn delete_by_id_leaves_others() {
        let store = ImageStore::new();
        store.place(placed(1, 0));
        store.place(placed(2, 0));
        store.delete(&ImageDelete {
            target: Some(b'i' as u32),
            id: 1,
            placement: 0,
        });
        let left = store.snapshot();
        assert_eq!(left.len(), 1);
        assert_eq!(left[0].id, 2);
    }

    #[test]
    fn unknown_selector_is_a_no_op() {
        let store = ImageStore::new();
        store.place(placed(1, 0));
        // `z` (by z-index) isn't modeled; the image must survive.
        store.delete(&ImageDelete {
            target: Some(b'z' as u32),
            id: 0,
            placement: 0,
        });
        assert_eq!(store.snapshot().len(), 1);
    }

    #[test]
    fn overflow_drops_the_oldest() {
        let store = ImageStore::new();
        for i in 0..(MAX_IMAGES as u32 + 5) {
            store.place(placed(i + 1, 0));
        }
        let left = store.snapshot();
        assert_eq!(left.len(), MAX_IMAGES);
        assert_eq!(left[0].id, 6, "the five oldest aged out");
    }

    #[test]
    fn replacing_a_frame_retires_the_old_render_image() {
        let store = ImageStore::new();
        store.place(placed(7, 1));
        let image = store.snapshot().pop().unwrap();
        assert!(store.claim_for_paint(&image));
        // A same-id re-transmit (what a 60fps browser does) must retire the old
        // frame's render image so the paint path can evict its atlas tile.
        store.place(placed(7, 1));
        assert_eq!(store.snapshot().len(), 1, "still one live placement");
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
        for image in store.snapshot() {
            assert!(store.claim_for_paint(&image));
        }
        let _ = store.take_retired(); // drain the (none) from placement
        store.delete(&ImageDelete {
            target: Some(b'i' as u32),
            id: 1,
            placement: 0,
        });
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
        assert_eq!(store.snapshot().len(), 1);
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
        for image in store.snapshot() {
            assert!(store.claim_for_paint(&image));
        }
        store.delete(&ImageDelete {
            target: Some(b'i' as u32),
            id: 1,
            ..Default::default()
        });

        assert_eq!(
            store.take_for_release().len(),
            2,
            "release evicts both a retired frame and the current painted frame"
        );
        assert!(store.snapshot().is_empty());
        assert!(store.take_for_release().is_empty());
    }

    #[test]
    fn stale_snapshot_cannot_be_claimed_after_replacement() {
        let store = ImageStore::new();
        store.place(placed(7, 1));
        let stale = store.snapshot().pop().unwrap();
        store.place(placed(7, 1));

        assert!(
            !store.claim_for_paint(&stale),
            "a snapshot replaced before paint must not allocate an orphan atlas tile"
        );
    }
}
