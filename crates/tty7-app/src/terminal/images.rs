use gpui::{Bounds, Corners, Pixels, RenderImage, Window, point, size};
use std::collections::{HashMap, HashSet};
use std::sync::Arc;
use tty7_ghostty::*;

#[derive(Default)]
pub struct Images {
    textures: HashMap<u64, Arc<RenderImage>>,
    snapshot: u64,
    placements: Vec<(GhosttyImageLayer, u64, Bounds<Pixels>, Bounds<Pixels>)>,
}

impl Images {
    pub fn release(&mut self) -> impl Iterator<Item = Arc<RenderImage>> + '_ {
        self.placements.clear();
        self.textures.drain().map(|(_, texture)| texture)
    }

    pub(super) fn prepare(
        &mut self,
        terminal: &Terminal,
        state: &RenderState,
        geom: &super::element::CellGeom,
        snapshot: u64,
        window: &mut Window,
    ) {
        if self.snapshot != snapshot && state.hold_remaining().is_none() {
            for image in self.release() {
                let _ = window.drop_image(image);
            }
            self.snapshot = snapshot;
        }
        self.placements.clear();
        let Ok(mut images) = state.images() else {
            return;
        };
        let mut used = HashSet::new();
        let (mut screen_width, mut screen_height) = (0u32, 0u32);
        unsafe {
            terminal
                .get(
                    GHOSTTY_TERMINAL_DATA_WIDTH_PX,
                    (&mut screen_width as *mut u32).cast(),
                )
                .unwrap();
            terminal
                .get(
                    GHOSTTY_TERMINAL_DATA_HEIGHT_PX,
                    (&mut screen_height as *mut u32).cast(),
                )
                .unwrap();
        }
        let (cols, rows) = terminal.size().unwrap();
        let scale_x = geom.cell_width / (screen_width as f32 / cols as f32);
        let scale_y = geom.line_height / (screen_height as f32 / rows as f32);
        while images.advance() {
            let (mut id, mut width, mut height) = (0u32, 0u32, 0u32);
            let mut generation = 0u64;
            let mut image_layer = 0;
            let (mut col, mut row) = (0i32, 0i32);
            let (mut pixel_width, mut pixel_height) = (0u32, 0u32);
            let (
                mut offset_x,
                mut offset_y,
                mut source_x,
                mut source_y,
                mut source_width,
                mut source_height,
            ) = (0u32, 0u32, 0u32, 0u32, 0u32, 0u32);
            unsafe {
                if images
                    .get(
                        GHOSTTY_RENDER_STATE_IMAGE_DATA_IMAGE_ID,
                        (&mut id as *mut u32).cast(),
                    )
                    .is_err()
                {
                    continue;
                }
                images
                    .get(
                        GHOSTTY_RENDER_STATE_IMAGE_DATA_IMAGE_GENERATION,
                        (&mut generation as *mut u64).cast(),
                    )
                    .ok();
                used.insert(generation);
                images
                    .get(
                        GHOSTTY_RENDER_STATE_IMAGE_DATA_LAYER,
                        (&mut image_layer as *mut GhosttyImageLayer).cast(),
                    )
                    .unwrap();
                images
                    .get(
                        GHOSTTY_RENDER_STATE_IMAGE_DATA_VIEWPORT_COL,
                        (&mut col as *mut i32).cast(),
                    )
                    .ok();
                images
                    .get(
                        GHOSTTY_RENDER_STATE_IMAGE_DATA_VIEWPORT_ROW,
                        (&mut row as *mut i32).cast(),
                    )
                    .ok();
                images
                    .get(
                        GHOSTTY_RENDER_STATE_IMAGE_DATA_PIXEL_WIDTH,
                        (&mut pixel_width as *mut u32).cast(),
                    )
                    .ok();
                images
                    .get(
                        GHOSTTY_RENDER_STATE_IMAGE_DATA_PIXEL_HEIGHT,
                        (&mut pixel_height as *mut u32).cast(),
                    )
                    .ok();
                images
                    .get(
                        GHOSTTY_RENDER_STATE_IMAGE_DATA_CELL_OFFSET_X,
                        (&mut offset_x as *mut u32).cast(),
                    )
                    .unwrap();
                images
                    .get(
                        GHOSTTY_RENDER_STATE_IMAGE_DATA_CELL_OFFSET_Y,
                        (&mut offset_y as *mut u32).cast(),
                    )
                    .unwrap();
                images
                    .get(
                        GHOSTTY_RENDER_STATE_IMAGE_DATA_SOURCE_X,
                        (&mut source_x as *mut u32).cast(),
                    )
                    .unwrap();
                images
                    .get(
                        GHOSTTY_RENDER_STATE_IMAGE_DATA_SOURCE_Y,
                        (&mut source_y as *mut u32).cast(),
                    )
                    .unwrap();
                images
                    .get(
                        GHOSTTY_RENDER_STATE_IMAGE_DATA_SOURCE_WIDTH,
                        (&mut source_width as *mut u32).cast(),
                    )
                    .unwrap();
                images
                    .get(
                        GHOSTTY_RENDER_STATE_IMAGE_DATA_SOURCE_HEIGHT,
                        (&mut source_height as *mut u32).cast(),
                    )
                    .unwrap();
            }
            if !self.textures.contains_key(&generation) {
                let Ok(Some(image)) = terminal.image(id) else {
                    continue;
                };
                let mut current_generation = 0u64;
                if unsafe {
                    image.get(
                        GHOSTTY_KITTY_GRAPHICS_IMAGE_DATA_GENERATION,
                        (&mut current_generation as *mut u64).cast(),
                    )
                }
                .is_err()
                    || current_generation != generation
                {
                    continue;
                }
                let Ok(Some(pixels)) = image.pixels() else {
                    continue;
                };
                let mut format = 0;
                unsafe {
                    image
                        .get(
                            GHOSTTY_KITTY_GRAPHICS_IMAGE_DATA_WIDTH,
                            (&mut width as *mut u32).cast(),
                        )
                        .ok();
                    image
                        .get(
                            GHOSTTY_KITTY_GRAPHICS_IMAGE_DATA_HEIGHT,
                            (&mut height as *mut u32).cast(),
                        )
                        .ok();
                    image
                        .get(
                            GHOSTTY_KITTY_GRAPHICS_IMAGE_DATA_FORMAT,
                            (&mut format as *mut GhosttyKittyImageFormat).cast(),
                        )
                        .ok();
                }
                let pixels = match format {
                    GHOSTTY_KITTY_IMAGE_FORMAT_RGB => pixels
                        .chunks_exact(3)
                        .flat_map(|p| [p[2], p[1], p[0], 255])
                        .collect(),
                    GHOSTTY_KITTY_IMAGE_FORMAT_RGBA => pixels
                        .chunks_exact(4)
                        .flat_map(|p| [p[2], p[1], p[0], p[3]])
                        .collect(),
                    GHOSTTY_KITTY_IMAGE_FORMAT_GRAY => {
                        pixels.iter().flat_map(|&p| [p, p, p, 255]).collect()
                    }
                    GHOSTTY_KITTY_IMAGE_FORMAT_GRAY_ALPHA => pixels
                        .chunks_exact(2)
                        .flat_map(|p| [p[0], p[0], p[0], p[1]])
                        .collect(),
                    _ => continue,
                };
                let Some(buffer) = image::RgbaImage::from_raw(width, height, pixels) else {
                    continue;
                };
                let texture =
                    RenderImage::new(smallvec::SmallVec::from_elem(image::Frame::new(buffer), 1));
                self.textures.insert(generation, Arc::new(texture));
            }
            let texture = &self.textures[&generation];
            let bounds = Bounds {
                origin: point(
                    geom.origin.x + geom.cell_width * col as f32 + scale_x * offset_x as f32,
                    geom.origin.y + geom.line_height * row as f32 + scale_y * offset_y as f32,
                ),
                size: size(scale_x * pixel_width as f32, scale_y * pixel_height as f32),
            };
            let source_scale_x = bounds.size.width / source_width as f32;
            let source_scale_y = bounds.size.height / source_height as f32;
            let image_bounds = Bounds {
                origin: point(
                    bounds.origin.x - source_scale_x * source_x as f32,
                    bounds.origin.y - source_scale_y * source_y as f32,
                ),
                size: size(
                    source_scale_x * texture.size(0).width.0 as f32,
                    source_scale_y * texture.size(0).height.0 as f32,
                ),
            };
            self.placements
                .push((image_layer, generation, bounds, image_bounds));
        }
        self.textures.retain(|generation, image| {
            if used.contains(generation) {
                true
            } else {
                let _ = window.drop_image(image.clone());
                false
            }
        });
    }

    pub(super) fn paint(&self, layer: GhosttyImageLayer, window: &mut Window) {
        for &(image_layer, generation, bounds, image_bounds) in &self.placements {
            if image_layer == layer {
                let _ = window.paint_image(
                    bounds,
                    image_bounds,
                    Corners::default(),
                    self.textures[&generation].clone(),
                    0,
                    false,
                );
            }
        }
    }
}
