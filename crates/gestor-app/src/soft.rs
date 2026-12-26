//! CPU renderer that rasterizes egui's tessellated meshes straight into the
//! window's GDI DIB (top-down BGRA, alpha 255). It replaces the GPU present
//! path: glReadPixels on ANGLE cost 3-5 ms per frame even for tiny rects (GPU
//! sync + staging copy), while text/rect quads rasterize in ~1-2 ms on the
//! CPU and a partial frame only redraws its damage rectangle.

use eframe::egui::{self, epaint::Primitive, ClippedPrimitive, Color32, TextureId, TexturesDelta};
use std::collections::HashMap;
use std::sync::{Arc, Mutex};

pub struct SoftRenderer {
    /// DIB bits owned by the GDI surface; must stay valid until `set_target`.
    pixels: *mut u8,
    width: i32,
    height: i32,
    textures: HashMap<u64, Texture>,
    /// Rasterized quad bitmaps keyed by content (glyphs repeat across rows,
    /// cells and frames; blending a ready patch beats re-sampling the atlas).
    patches: Mutex<HashMap<u64, Arc<Patch>>>,
    /// Test hook: bypass the patch cache to compare against the direct path.
    pub no_patches: bool,
}

struct Patch {
    w: i32,
    /// Premultiplied `b | g<<8 | r<<16 | a<<24` pixels.
    px: Vec<u32>,
}

struct Texture {
    key: u64,
    w: usize,
    h: usize,
    px: Vec<Color32>,
    linear: bool,
    /// True while every texel satisfies r == g == b == a (premultiplied white
    /// coverage, e.g. the font atlas): sampling only needs one channel.
    alpha_mask: bool,
}

/// Destination for rasterization: the DIB bits (top-down BGRA).
#[derive(Clone, Copy)]
struct Canvas<'a> {
    pixels: *mut u8,
    width: i32,
    patches: &'a Mutex<HashMap<u64, Arc<Patch>>>,
    no_patches: bool,
}


fn tex_key(id: TextureId) -> u64 {
    match id {
        TextureId::Managed(id) => id,
        TextureId::User(id) => id | (1 << 63),
    }
}

impl SoftRenderer {
    pub fn new(pixels: *mut u8, width: i32, height: i32) -> Self {
        Self {
            pixels,
            width,
            height,
            textures: HashMap::new(),
            patches: Mutex::new(HashMap::new()),
            no_patches: false,
        }
    }

    pub fn set_target(&mut self, pixels: *mut u8, width: i32, height: i32) {
        self.pixels = pixels;
        self.width = width;
        self.height = height;
    }

    /// Mirror egui_glow's texture bookkeeping: `pos.is_none()` replaces the
    /// whole texture, `Some(pos)` patches a sub-rectangle; `free` drops them.
    pub fn apply_textures(&mut self, delta: &TexturesDelta) {
        for (id, deltas) in &delta.set {
            let key = tex_key(*id);
            let tex = self.textures.entry(key).or_insert_with(|| Texture {
                key,
                w: 0,
                h: 0,
                px: Vec::new(),
                linear: true,
                alpha_mask: true,
            });
            for image_delta in deltas {
                let egui::ImageData::Color(image) = &image_delta.image;
                tex.linear = matches!(
                    image_delta.options.magnification,
                    egui::TextureFilter::Linear
                );
                let mask_ok = image.pixels.iter().all(|c| {
                    let a = c.to_array();
                    a[0] == a[3] && a[1] == a[3] && a[2] == a[3]
                });
                match image_delta.pos {
                    None => {
                        tex.w = image.size[0];
                        tex.h = image.size[1];
                        tex.px = image.pixels.clone();
                        tex.alpha_mask = mask_ok;
                    }
                    Some([px, py]) => {
                        let [w, h] = image.size;
                        if px + w <= tex.w && py + h <= tex.h {
                            for row in 0..h {
                                let dst = (py + row) * tex.w + px;
                                tex.px[dst..dst + w]
                                    .copy_from_slice(&image.pixels[row * w..(row + 1) * w]);
                            }
                        }
                        tex.alpha_mask &= mask_ok;
                    }
                }
            }
        }
        for id in &delta.free {
            self.textures.remove(&tex_key(*id));
        }
    }

    /// Draw one egui frame. `damage` is `[x, y, w, h]` in physical pixels and
    /// limits all work to that rectangle; the rectangle is first filled with
    /// `clear` and then every primitive overlapping it is drawn clipped to it.
    /// Large regions are split into horizontal bands rasterized on `threads`
    /// scoped worker threads (rows are independent, prim order is kept).
    pub fn render(
        &self,
        primitives: &[ClippedPrimitive],
        pixels_per_point: f32,
        clear: [u8; 3],
        damage: Option<[i32; 4]>,
        threads: usize,
    ) {
        let (dx, dy, dw, dh) = match damage {
            Some(r) => (r[0], r[1], r[2], r[3]),
            None => (0, 0, self.width, self.height),
        };
        let dx0 = dx.max(0);
        let dy0 = dy.max(0);
        let dx1 = (dx + dw).min(self.width);
        let dy1 = (dy + dh).min(self.height);
        if dx0 >= dx1 || dy0 >= dy1 {
            return;
        }
        let height = dy1 - dy0;
        let area = i64::from(dx1 - dx0) * i64::from(height);
        let bands = threads
            .min(((height + 39) / 40).max(1) as usize)
            .min(8);
        if threads <= 1 || area < 150_000 || bands <= 1 {
            self.render_rect(primitives, pixels_per_point, clear, [dx0, dy0, dx1, dy1]);
            return;
        }
        #[derive(Clone, Copy)]
        struct SendPtr(*mut u8);
        unsafe impl Send for SendPtr {}
        impl SendPtr {
            fn ptr(self) -> *mut u8 {
                self.0
            }
        }
        let pixels = SendPtr(self.pixels);
        let width = self.width;
        let textures = &self.textures;
        let patches = &self.patches;
        let no_patches = self.no_patches;
        let band_h = (height + bands as i32 - 1) / bands as i32;
        std::thread::scope(|scope| {
            for k in 0..bands {
                let y0 = dy0 + k as i32 * band_h;
                let y1 = (y0 + band_h).min(dy1);
                if y0 >= y1 {
                    continue;
                }
                let rect = [dx0, y0, dx1, y1];
                let pixels = pixels;
                scope.spawn(move || {
                    let canvas = Canvas {
                        pixels: pixels.ptr(),
                        width,
                        patches,
                        no_patches,
                    };
                    render_rect_into(canvas, textures, primitives, pixels_per_point, clear, rect);
                });
            }
        });
    }

    fn render_rect(
        &self,
        primitives: &[ClippedPrimitive],
        pixels_per_point: f32,
        clear: [u8; 3],
        rect: [i32; 4],
    ) {
        let canvas = Canvas {
            pixels: self.pixels,
            width: self.width,
            patches: &self.patches,
            no_patches: self.no_patches,
        };
        render_rect_into(
            canvas,
            &self.textures,
            primitives,
            pixels_per_point,
            clear,
            rect,
        );
    }

}

fn render_rect_into(
    canvas: Canvas<'_>,
    textures: &HashMap<u64, Texture>,
    primitives: &[ClippedPrimitive],
    pixels_per_point: f32,
    clear: [u8; 3],
    rect: [i32; 4],
) {
    let [dx0, dy0, dx1, dy1] = rect;
    canvas.fill_rect([dx0, dy0, dx1, dy1], [clear[0], clear[1], clear[2], 255]);
    for prim in primitives {
        let clip = prim.clip_rect;
        let cx0 = (clip.min.x * pixels_per_point).floor() as i32;
        let cy0 = (clip.min.y * pixels_per_point).floor() as i32;
        let cx1 = (clip.max.x * pixels_per_point).ceil() as i32;
        let cy1 = (clip.max.y * pixels_per_point).ceil() as i32;
        let r = [cx0.max(dx0), cy0.max(dy0), cx1.min(dx1), cy1.min(dy1)];
        if r[0] >= r[2] || r[1] >= r[3] {
            continue;
        }
        let Primitive::Mesh(mesh) = &prim.primitive else {
            continue;
        };
        if let Some(tex) = textures.get(&tex_key(mesh.texture_id)) {
            canvas.draw_mesh(tex, mesh, pixels_per_point, r);
        }
    }
}

impl Canvas<'_> {
    fn fill_rect(&self, rect: [i32; 4], rgba: [u8; 4]) {
        let [x0, y0, x1, y1] = rect;
        let stride = self.width as usize * 4;
        let bg = u32::from(rgba[2]);
        let gr = u32::from(rgba[1]);
        let rr = u32::from(rgba[0]);
        for y in y0 as usize..y1 as usize {
            let row = unsafe {
                std::slice::from_raw_parts_mut(
                    self.pixels.add(y * stride + x0 as usize * 4),
                    (x1 - x0) as usize * 4,
                )
            };
            if rgba[3] == 255 {
                let packed = (255u32 << 24) | (rr << 16) | (gr << 8) | bg;
                let words = unsafe {
                    std::slice::from_raw_parts_mut(row.as_mut_ptr() as *mut u32, row.len() / 4)
                };
                words.fill(packed);
            } else {
                for px in row.chunks_exact_mut(4) {
                    let inv = u32::from(255 - rgba[3]);
                    px[0] = (bg + (u32::from(px[0]) * inv + 127) / 255) as u8;
                    px[1] = (gr + (u32::from(px[1]) * inv + 127) / 255) as u8;
                    px[2] = (rr + (u32::from(px[2]) * inv + 127) / 255) as u8;
                    px[3] = 255;
                }
            }
        }
    }

    fn draw_mesh(&self, tex: &Texture, mesh: &egui::Mesh, ppp: f32, clip: [i32; 4]) {
        let verts = &mesh.vertices;
        let idx = &mesh.indices;
        let mut i = 0usize;
        // epaint quads: vertices [left_top, right_top, left_bottom, right_bottom],
        // indices [a, b, c, c, b, d].
        while i + 6 <= idx.len() {
            let (a, b, c) = (
                idx[i] as usize,
                idx[i + 1] as usize,
                idx[i + 2] as usize,
            );
            if idx[i + 3] as usize == c
                && idx[i + 4] as usize == b
                && self.try_rect_quad(
                    tex,
                    &verts[a],
                    &verts[b],
                    &verts[c],
                    &verts[idx[i + 5] as usize],
                    ppp,
                    clip,
                )
            {
                i += 6;
                continue;
            }
            self.draw_triangle(tex, &verts[a], &verts[b], &verts[c], ppp, clip);
            i += 3;
        }
        while i + 3 <= idx.len() {
            let (a, b, c) = (
                idx[i] as usize,
                idx[i + 1] as usize,
                idx[i + 2] as usize,
            );
            self.draw_triangle(tex, &verts[a], &verts[b], &verts[c], ppp, clip);
            i += 3;
        }
    }

    /// Fast path for epaint's axis-aligned rectangles: corners in epaint order
    /// `[left_top, right_top, left_bottom, right_bottom]`.
    #[allow(clippy::too_many_arguments)]
    fn try_rect_quad(
        &self,
        tex: &Texture,
        p0: &egui::epaint::Vertex,
        p1: &egui::epaint::Vertex,
        p2: &egui::epaint::Vertex,
        p3: &egui::epaint::Vertex,
        ppp: f32,
        clip: [i32; 4],
    ) -> bool {
        if p0.pos.x != p2.pos.x
            || p1.pos.x != p3.pos.x
            || p0.pos.y != p1.pos.y
            || p2.pos.y != p3.pos.y
            || p1.pos.x <= p0.pos.x
            || p2.pos.y <= p0.pos.y
        {
            return false;
        }
        let x0f = p0.pos.x * ppp;
        let y0f = p0.pos.y * ppp;
        let x1f = p1.pos.x * ppp;
        let y1f = p2.pos.y * ppp;
        let ix0 = (x0f.floor() as i32).max(clip[0]);
        let iy0 = (y0f.floor() as i32).max(clip[1]);
        let ix1 = (x1f.ceil() as i32).min(clip[2]);
        let iy1 = (y1f.ceil() as i32).min(clip[3]);
        if ix0 >= ix1 || iy0 >= iy1 {
            return true;
        }
        let inv_w = 1.0 / (x1f - x0f);
        let inv_h = 1.0 / (y1f - y0f);
        let cols = [
            color_f(p0.color),
            color_f(p1.color),
            color_f(p2.color),
            color_f(p3.color),
        ];
        let solid_col = cols[0] == cols[1] && cols[0] == cols[2] && cols[0] == cols[3];
        let uv = [
            [p0.uv.x, p0.uv.y],
            [p1.uv.x, p1.uv.y],
            [p2.uv.x, p2.uv.y],
            [p3.uv.x, p3.uv.y],
        ];
        // Constant UV + solid colour = one sampled texel for the whole rect
        // (egui panel backgrounds, buttons, selection rows): plain fill beats
        // walking a span with texture math per pixel.
        if solid_col && p0.uv == p1.uv && p0.uv == p2.uv && p0.uv == p3.uv && tex.w > 0 && tex.h > 0
        {
            let t = sample_texel(tex, p0.uv.x, p0.uv.y);
            let c = [
                ((cols[0][0].round().clamp(0.0, 255.0) as u32 * u32::from(t[0]) + 127) / 255).min(255),
                ((cols[0][1].round().clamp(0.0, 255.0) as u32 * u32::from(t[1]) + 127) / 255).min(255),
                ((cols[0][2].round().clamp(0.0, 255.0) as u32 * u32::from(t[2]) + 127) / 255).min(255),
                ((cols[0][3].round().clamp(0.0, 255.0) as u32 * u32::from(t[3]) + 127) / 255).min(255),
            ];
            if c[3] != 0 {
                self.fill_rect(
                    [ix0, iy0, ix1, iy1],
                    [c[0] as u8, c[1] as u8, c[2] as u8, c[3] as u8],
                );
            }
            return true;
        }
        if solid_col && tex.linear && tex.alpha_mask && !self.no_patches {
            let qx0 = x0f.floor() as i32;
            let qy0 = y0f.floor() as i32;
            let qw = x1f.ceil() as i32 - qx0;
            let qh = y1f.ceil() as i32 - qy0;
            if qw >= 1 && qh >= 1 && qw <= 128 && qh <= 128 {
                let key = patch_key(
                    tex.key,
                    cols[0],
                    qw,
                    qh,
                    [x0f - qx0 as f32, y0f - qy0 as f32],
                    uv,
                );
                let cached = self.patches.lock().unwrap().get(&key).cloned();
                let patch = match cached {
                    Some(p) => p,
                    None => {
                        let p = Arc::new(build_patch(
                            tex,
                            cols[0],
                            [x0f, y0f, x1f, y1f],
                            uv,
                            qx0,
                            qy0,
                            qw,
                            qh,
                        ));
                        let mut map = self.patches.lock().unwrap();
                        if map.len() >= 4096 {
                            map.clear();
                        }
                        map.insert(key, p.clone());
                        p
                    }
                };
                self.blit_patch(&patch, ix0 - qx0, iy0 - qy0, ix0, iy0, ix1 - ix0, iy1 - iy0);
                return true;
            }
        }
        for y in iy0..iy1 {
            let sy = (y as f32 + 0.5 - y0f) * inv_h;
            let uvl = [
                lerp(uv[0][0], uv[2][0], sy),
                lerp(uv[0][1], uv[2][1], sy),
            ];
            let uvr = [
                lerp(uv[1][0], uv[3][0], sy),
                lerp(uv[1][1], uv[3][1], sy),
            ];
            let duv = [(uvr[0] - uvl[0]) * inv_w, (uvr[1] - uvl[1]) * inv_w];
            let start = ix0 as f32 + 0.5 - x0f;
            let uv0 = [uvl[0] + duv[0] * start, uvl[1] + duv[1] * start];
            let (c0, dc) = if solid_col {
                (cols[0], [0.0; 4])
            } else {
                let cl = [
                    lerp(cols[0][0], cols[2][0], sy),
                    lerp(cols[0][1], cols[2][1], sy),
                    lerp(cols[0][2], cols[2][2], sy),
                    lerp(cols[0][3], cols[2][3], sy),
                ];
                let cr = [
                    lerp(cols[1][0], cols[3][0], sy),
                    lerp(cols[1][1], cols[3][1], sy),
                    lerp(cols[1][2], cols[3][2], sy),
                    lerp(cols[1][3], cols[3][3], sy),
                ];
                let dc = [
                    (cr[0] - cl[0]) * inv_w,
                    (cr[1] - cl[1]) * inv_w,
                    (cr[2] - cl[2]) * inv_w,
                    (cr[3] - cl[3]) * inv_w,
                ];
                (
                    [
                        cl[0] + dc[0] * start,
                        cl[1] + dc[1] * start,
                        cl[2] + dc[2] * start,
                        cl[3] + dc[3] * start,
                    ],
                    dc,
                )
            };
            self.span(
                tex, y, ix0, ix1, uv0, duv, c0, dc, solid_col,
            );
        }
        true
    }

    /// Scanline triangle rasterizer: walks only the covered span of each row
    /// (feather strips and rounded corners have fat bounding boxes but thin
    /// coverage, so a bbox loop wasted most of its time outside the triangle).
    #[allow(clippy::too_many_arguments)]
    fn draw_triangle(
        &self,
        tex: &Texture,
        v0: &egui::epaint::Vertex,
        v1: &egui::epaint::Vertex,
        v2: &egui::epaint::Vertex,
        ppp: f32,
        clip: [i32; 4],
    ) {
        let c0 = color_f(v0.color);
        let c1 = color_f(v1.color);
        let c2 = color_f(v2.color);
        let solid_col = v0.color == v1.color && v0.color == v2.color;
        let mut a = [
            v0.pos.x * ppp,
            v0.pos.y * ppp,
            v0.uv.x,
            v0.uv.y,
            c0[0],
            c0[1],
            c0[2],
            c0[3],
        ];
        let mut b = [
            v1.pos.x * ppp,
            v1.pos.y * ppp,
            v1.uv.x,
            v1.uv.y,
            c1[0],
            c1[1],
            c1[2],
            c1[3],
        ];
        let mut c = [
            v2.pos.x * ppp,
            v2.pos.y * ppp,
            v2.uv.x,
            v2.uv.y,
            c2[0],
            c2[1],
            c2[2],
            c2[3],
        ];
        if a[1] > b[1] {
            std::mem::swap(&mut a, &mut b);
        }
        if b[1] > c[1] {
            std::mem::swap(&mut b, &mut c);
        }
        if a[1] > b[1] {
            std::mem::swap(&mut a, &mut b);
        }
        if c[1] - a[1] < 1e-6 {
            return;
        }
        let edge = |p: &[f32; 8], q: &[f32; 8], yc: f32| -> [f32; 8] {
            let dy = q[1] - p[1];
            let t = if dy.abs() < 1e-9 { 0.0 } else { (yc - p[1]) / dy };
            let mut out = [0.0f32; 8];
            for k in 0..8 {
                out[k] = if k == 1 { yc } else { p[k] + (q[k] - p[k]) * t };
            }
            out
        };
        let y_start = ((a[1] - 0.5).ceil() as i32).max(clip[1]);
        let y_end = ((c[1] - 0.5).ceil() as i32).min(clip[3]);
        for y in y_start..y_end {
            let yc = y as f32 + 0.5;
            let long = edge(&a, &c, yc);
            let short = if a[1] < b[1] && yc < b[1] {
                edge(&a, &b, yc)
            } else if b[1] < c[1] {
                edge(&b, &c, yc)
            } else {
                edge(&a, &b, yc)
            };
            let (l, r) = if long[0] <= short[0] {
                (long, short)
            } else {
                (short, long)
            };
            let span_w = r[0] - l[0];
            if span_w <= 1e-5 {
                continue;
            }
            let x0 = ((l[0] - 0.5).ceil() as i32).max(clip[0]);
            let x1 = ((r[0] - 0.5).ceil() as i32).min(clip[2]);
            if x0 >= x1 {
                continue;
            }
            let inv = 1.0 / span_w;
            let t0 = (x0 as f32 + 0.5 - l[0]) * inv;
            let uv0 = [
                l[2] + (r[2] - l[2]) * t0,
                l[3] + (r[3] - l[3]) * t0,
            ];
            let duv = [(r[2] - l[2]) * inv, (r[3] - l[3]) * inv];
            let (c0p, dc) = if solid_col {
                ([l[4], l[5], l[6], l[7]], [0.0; 4])
            } else {
                let mut dc = [0.0f32; 4];
                let mut c0p = [0.0f32; 4];
                for k in 0..4 {
                    dc[k] = (r[4 + k] - l[4 + k]) * inv;
                    c0p[k] = l[4 + k] + dc[k] * t0;
                }
                (c0p, dc)
            };
            self.span(tex, y, x0, x1, uv0, duv, c0p, dc, solid_col);
        }
    }

    /// Rasterize one horizontal span: texture sample (integer bilinear, or a
    /// single channel for alpha-mask textures like the font atlas), optional
    /// per-pixel colour interpolation, premultiplied "over" into BGRA.
    #[allow(clippy::too_many_arguments)]
    fn span(
        &self,
        tex: &Texture,
        y: i32,
        x0: i32,
        x1: i32,
        uv0: [f32; 2],
        duv: [f32; 2],
        c0: [f32; 4],
        dc: [f32; 4],
        solid_col: bool,
    ) {
        let count = (x1 - x0) as usize;
        if count == 0 {
            return;
        }
        let tw = tex.w as i32;
        let th = tex.h as i32;
        if tw == 0 || th == 0 {
            return;
        }
        let stride = self.width as usize * 4;
        let base = unsafe { self.pixels.add(y as usize * stride + x0 as usize * 4) };
        let mut u = uv0[0];
        let mut v = uv0[1];
        let (su, sv) = (duv[0], duv[1]);
        let c_solid = [
            c0[0].round().clamp(0.0, 255.0) as u32,
            c0[1].round().clamp(0.0, 255.0) as u32,
            c0[2].round().clamp(0.0, 255.0) as u32,
            c0[3].round().clamp(0.0, 255.0) as u32,
        ];
        if solid_col && c_solid[3] == 0 {
            return;
        }
        let mut col = c0;
        let v_fixed = sv == 0.0;
        let mut row_y = [0usize; 2];
        let mut row_w = [0u32; 2];
        if tex.linear && v_fixed {
            let sy2 = v * th as f32 - 0.5;
            let y0f2 = sy2.floor();
            let fy = ((sy2 - y0f2) * 256.0) as u32;
            row_y = [
                (y0f2 as i32).clamp(0, th - 1) as usize,
                ((y0f2 as i32) + 1).clamp(0, th - 1) as usize,
            ];
            row_w = [256 - fy, fy];
        }
        let twu = tw as usize;
        let px = tex.px.as_slice();
        for i in 0..count {
            let t: [u8; 4];
            if !tex.linear {
                let xi = ((u * tex.w as f32).floor() as i32).clamp(0, tw - 1) as usize;
                let yi = ((v * tex.h as f32).floor() as i32).clamp(0, th - 1) as usize;
                t = unsafe { (*px.get_unchecked(yi * twu + xi)).to_array() };
            } else {
                let sx = u * tw as f32 - 0.5;
                let x0fl = sx.floor();
                let fx = ((sx - x0fl) * 256.0) as u32;
                let wx0 = 256 - fx;
                let xi0 = (x0fl as i32).clamp(0, tw - 1) as usize;
                let xi1 = ((x0fl as i32) + 1).clamp(0, tw - 1) as usize;
                let (ya, yb, wa, wb) = if v_fixed {
                    (row_y[0], row_y[1], row_w[0], row_w[1])
                } else {
                    let sy2 = v * th as f32 - 0.5;
                    let y0f2 = sy2.floor();
                    let fy = ((sy2 - y0f2) * 256.0) as u32;
                    (
                        (y0f2 as i32).clamp(0, th - 1) as usize,
                        ((y0f2 as i32) + 1).clamp(0, th - 1) as usize,
                        256 - fy,
                        fy,
                    )
                };
                if tex.alpha_mask {
                    let a8 = unsafe {
                        let a00 = u32::from(px.get_unchecked(ya * twu + xi0).to_array()[3]);
                        let a10 = u32::from(px.get_unchecked(ya * twu + xi1).to_array()[3]);
                        let a01 = u32::from(px.get_unchecked(yb * twu + xi0).to_array()[3]);
                        let a11 = u32::from(px.get_unchecked(yb * twu + xi1).to_array()[3]);
                        let top = a00 * wx0 + a10 * fx;
                        let bot = a01 * wx0 + a11 * fx;
                        ((top * wa + bot * wb) + 32768) >> 16
                    };
                    t = [a8 as u8; 4];
                } else {
                    let p00 = unsafe { (*px.get_unchecked(ya * twu + xi0)).to_array() };
                    let p10 = unsafe { (*px.get_unchecked(ya * twu + xi1)).to_array() };
                    let p01 = unsafe { (*px.get_unchecked(yb * twu + xi0)).to_array() };
                    let p11 = unsafe { (*px.get_unchecked(yb * twu + xi1)).to_array() };
                    let mut out = [0u8; 4];
                    for k in 0..4 {
                        let top = u32::from(p00[k]) * wx0 + u32::from(p10[k]) * fx;
                        let bot = u32::from(p01[k]) * wx0 + u32::from(p11[k]) * fx;
                        out[k] = (((top * wa + bot * wb) + 32768) >> 16) as u8;
                    }
                    t = out;
                }
            }
            if t[3] != 0 {
                let (cr, cg, cb, ca) = if solid_col {
                    (c_solid[0], c_solid[1], c_solid[2], c_solid[3])
                } else {
                    (
                        col[0].round().clamp(0.0, 255.0) as u32,
                        col[1].round().clamp(0.0, 255.0) as u32,
                        col[2].round().clamp(0.0, 255.0) as u32,
                        col[3].round().clamp(0.0, 255.0) as u32,
                    )
                };
                let r = (cr * u32::from(t[0]) + 127) / 255;
                let g = (cg * u32::from(t[1]) + 127) / 255;
                let b = (cb * u32::from(t[2]) + 127) / 255;
                let a = (ca * u32::from(t[3]) + 127) / 255;
                unsafe {
                    let d = base.add(i * 4);
                    if a >= 255 {
                        *d = b.min(255) as u8;
                        *d.add(1) = g.min(255) as u8;
                        *d.add(2) = r.min(255) as u8;
                        *d.add(3) = 255;
                    } else {
                        let inv = 255 - a;
                        *d = (b + (u32::from(*d) * inv + 127) / 255).min(255) as u8;
                        *d.add(1) = (g + (u32::from(*d.add(1)) * inv + 127) / 255).min(255) as u8;
                        *d.add(2) = (r + (u32::from(*d.add(2)) * inv + 127) / 255).min(255) as u8;
                        *d.add(3) = 255;
                    }
                }
            }
            u += su;
            v += sv;
            if !solid_col {
                col[0] += dc[0];
                col[1] += dc[1];
                col[2] += dc[2];
                col[3] += dc[3];
            }
        }
    }

    /// Blend a premultiplied patch (`sx, sy` offset inside it) into the DIB at
    /// `dx, dy`, `w x h` pixels, with the same rounding as `span`.
    #[allow(clippy::too_many_arguments)]
    fn blit_patch(
        &self,
        patch: &Patch,
        sx: i32,
        sy: i32,
        dx: i32,
        dy: i32,
        w: i32,
        h: i32,
    ) {
        let stride = self.width as usize * 4;
        for row in 0..h {
            let sbase = ((sy + row) * patch.w + sx) as usize;
            for col in 0..w {
                let s = patch.px[sbase + col as usize];
                let a = s >> 24;
                if a == 0 {
                    continue;
                }
                let b = s & 255;
                let g = (s >> 8) & 255;
                let r = (s >> 16) & 255;
                unsafe {
                    let d = self
                        .pixels
                        .add((dy + row) as usize * stride + (dx + col) as usize * 4);
                    if a >= 255 {
                        *d = b as u8;
                        *d.add(1) = g as u8;
                        *d.add(2) = r as u8;
                        *d.add(3) = 255;
                    } else {
                        let inv = 255 - a;
                        *d = (b + (u32::from(*d) * inv + 127) / 255).min(255) as u8;
                        *d.add(1) = (g + (u32::from(*d.add(1)) * inv + 127) / 255).min(255) as u8;
                        *d.add(2) = (r + (u32::from(*d.add(2)) * inv + 127) / 255).min(255) as u8;
                        *d.add(3) = 255;
                    }
                }
            }
        }
    }
}

/// Single-texel sample with the same rules as `span` (nearest or bilinear,
/// one channel for alpha-mask textures).
fn sample_texel(tex: &Texture, u: f32, v: f32) -> [u8; 4] {
    let tw = tex.w as i32;
    let th = tex.h as i32;
    let twu = tex.w;
    let px = tex.px.as_slice();
    if !tex.linear {
        let xi = ((u * tex.w as f32).floor() as i32).clamp(0, tw - 1) as usize;
        let yi = ((v * tex.h as f32).floor() as i32).clamp(0, th - 1) as usize;
        return unsafe { (*px.get_unchecked(yi * twu + xi)).to_array() };
    }
    let sx = u * tw as f32 - 0.5;
    let sy = v * th as f32 - 0.5;
    let x0 = sx.floor();
    let y0 = sy.floor();
    let fx = ((sx - x0) * 256.0) as u32;
    let fy = ((sy - y0) * 256.0) as u32;
    let (wx0, wy0) = (256 - fx, 256 - fy);
    let xi0 = (x0 as i32).clamp(0, tw - 1) as usize;
    let xi1 = ((x0 as i32) + 1).clamp(0, tw - 1) as usize;
    let ya = (y0 as i32).clamp(0, th - 1) as usize;
    let yb = ((y0 as i32) + 1).clamp(0, th - 1) as usize;
    if tex.alpha_mask {
        let a8 = unsafe {
            let a00 = u32::from(px.get_unchecked(ya * twu + xi0).to_array()[3]);
            let a10 = u32::from(px.get_unchecked(ya * twu + xi1).to_array()[3]);
            let a01 = u32::from(px.get_unchecked(yb * twu + xi0).to_array()[3]);
            let a11 = u32::from(px.get_unchecked(yb * twu + xi1).to_array()[3]);
            let top = a00 * wx0 + a10 * fx;
            let bot = a01 * wx0 + a11 * fx;
            (((top * wy0 + bot * fy) + 32768) >> 16) as u8
        };
        return [a8; 4];
    }
    let p00 = unsafe { px.get_unchecked(ya * twu + xi0).to_array() };
    let p10 = unsafe { px.get_unchecked(ya * twu + xi1).to_array() };
    let p01 = unsafe { px.get_unchecked(yb * twu + xi0).to_array() };
    let p11 = unsafe { px.get_unchecked(yb * twu + xi1).to_array() };
    let mut out = [0u8; 4];
    for k in 0..4 {
        let top = u32::from(p00[k]) * wx0 + u32::from(p10[k]) * fx;
        let bot = u32::from(p01[k]) * wx0 + u32::from(p11[k]) * fx;
        out[k] = (((top * wy0 + bot * fy) + 32768) >> 16) as u8;
    }
    out
}

fn patch_key(
    tex: u64,
    col: [f32; 4],
    w: i32,
    h: i32,
    phase: [f32; 2],
    uv: [[f32; 2]; 4],
) -> u64 {
    let mut k = 0xcbf29ce484222325u64;
    let mut mix = |v: u64| {
        k ^= v;
        k = k.wrapping_mul(0x100000001b3);
    };
    mix(tex);
    mix(u64::from(w as u32) | u64::from(h as u32) << 32);
    for c in col {
        mix(u64::from(c.to_bits()));
    }
    for p in phase {
        mix(u64::from(p.to_bits()));
    }
    for p in uv {
        mix((u64::from(p[0].to_bits()) << 32) | u64::from(p[1].to_bits()));
    }
    k
}

/// Rasterize an axis-aligned solid-colour quad over an alpha-mask linear
/// texture into a patch covering pixels `[qx0, qx0+w) x [qy0, qy0+h)`.
/// Mirrors the math in `try_rect_quad` + `span` so output is bit-identical.
#[allow(clippy::too_many_arguments)]
fn build_patch(
    tex: &Texture,
    col: [f32; 4],
    r: [f32; 4],
    uv: [[f32; 2]; 4],
    qx0: i32,
    qy0: i32,
    w: i32,
    h: i32,
) -> Patch {
    let [x0f, y0f, x1f, y1f] = r;
    let inv_w = 1.0 / (x1f - x0f);
    let inv_h = 1.0 / (y1f - y0f);
    let c = [
        col[0].round().clamp(0.0, 255.0) as u32,
        col[1].round().clamp(0.0, 255.0) as u32,
        col[2].round().clamp(0.0, 255.0) as u32,
        col[3].round().clamp(0.0, 255.0) as u32,
    ];
    let tw = tex.w as i32;
    let th = tex.h as i32;
    let twu = tex.w;
    let px = tex.px.as_slice();
    let mut out = vec![0u32; (w * h) as usize];
    if c[3] == 0 {
        return Patch { w, px: out };
    }
    for yy in 0..h {
        let y = qy0 + yy;
        let sy = (y as f32 + 0.5 - y0f) * inv_h;
        let uvl = [lerp(uv[0][0], uv[2][0], sy), lerp(uv[0][1], uv[2][1], sy)];
        let uvr = [lerp(uv[1][0], uv[3][0], sy), lerp(uv[1][1], uv[3][1], sy)];
        let duv = [(uvr[0] - uvl[0]) * inv_w, (uvr[1] - uvl[1]) * inv_w];
        let start = qx0 as f32 + 0.5 - x0f;
        let mut u = uvl[0] + duv[0] * start;
        let v = uvl[1] + duv[1] * start;
        let sy2 = v * th as f32 - 0.5;
        let y0f2 = sy2.floor();
        let fy = ((sy2 - y0f2) * 256.0) as u32;
        let ya = (y0f2 as i32).clamp(0, th - 1) as usize;
        let yb = ((y0f2 as i32) + 1).clamp(0, th - 1) as usize;
        let (wa, wb) = (256 - fy, fy);
        for xx in 0..w {
            let sx = u * tw as f32 - 0.5;
            let x0fl = sx.floor();
            let fx = ((sx - x0fl) * 256.0) as u32;
            let wx0 = 256 - fx;
            let xi0 = (x0fl as i32).clamp(0, tw - 1) as usize;
            let xi1 = ((x0fl as i32) + 1).clamp(0, tw - 1) as usize;
            let a8 = unsafe {
                let a00 = u32::from(px.get_unchecked(ya * twu + xi0).to_array()[3]);
                let a10 = u32::from(px.get_unchecked(ya * twu + xi1).to_array()[3]);
                let a01 = u32::from(px.get_unchecked(yb * twu + xi0).to_array()[3]);
                let a11 = u32::from(px.get_unchecked(yb * twu + xi1).to_array()[3]);
                let top = a00 * wx0 + a10 * fx;
                let bot = a01 * wx0 + a11 * fx;
                ((top * wa + bot * wb) + 32768) >> 16
            };
            if a8 != 0 {
                let r8 = ((c[0] * a8 + 127) / 255).min(255);
                let g8 = ((c[1] * a8 + 127) / 255).min(255);
                let b8 = ((c[2] * a8 + 127) / 255).min(255);
                let al = ((c[3] * a8 + 127) / 255).min(255);
                out[(yy * w + xx) as usize] = (al << 24) | (r8 << 16) | (g8 << 8) | b8;
            }
            u += duv[0];
        }
    }
    Patch { w, px: out }
}

#[inline]
fn lerp(a: f32, b: f32, t: f32) -> f32 {
    a + (b - a) * t
}

#[inline]
fn color_f(c: Color32) -> [f32; 4] {
    let a = c.to_array();
    [
        f32::from(a[0]),
        f32::from(a[1]),
        f32::from(a[2]),
        f32::from(a[3]),
    ]
}

#[cfg(test)]
mod tests {
    use super::*;
    use eframe::egui::epaint::{Mesh, Vertex};
    use eframe::egui::{pos2, Color32, Rect};

    fn white_tex(r: &mut SoftRenderer) {
        let mut delta = TexturesDelta::default();
        delta.push(
            TextureId::Managed(0),
            egui::epaint::ImageDelta {
                image: egui::ImageData::Color(std::sync::Arc::new(egui::ColorImage {
                    size: [2, 2],
                    source_size: egui::vec2(2.0, 2.0),
                    pixels: vec![Color32::WHITE; 4],
                })),
                pos: None,
                options: egui::TextureOptions::NEAREST,
            },
        );
        r.apply_textures(&delta);
    }

    #[test]
    fn solid_rect_lands_at_the_right_pixels_in_bgra() {
        let mut buf = vec![0u8; 16 * 8 * 4];
        let mut r = SoftRenderer::new(buf.as_mut_ptr(), 16, 8);
        white_tex(&mut r);
        let mut mesh = Mesh::default();
        mesh.texture_id = TextureId::Managed(0);
        let rect = Rect::from_min_max(pos2(2.0, 3.0), pos2(6.0, 5.0));
        mesh.add_colored_rect(rect, Color32::from_rgb(255, 0, 0));
        let prim = ClippedPrimitive {
            clip_rect: Rect::from_min_max(pos2(0.0, 0.0), pos2(16.0, 8.0)),
            primitive: Primitive::Mesh(mesh),
        };
        r.render(&[prim], 1.0, [255, 255, 255], None, 1);
        let px = |x: usize, y: usize| -> [u8; 4] {
            let o = (y * 16 + x) * 4;
            [buf[o], buf[o + 1], buf[o + 2], buf[o + 3]]
        };
        assert_eq!(px(2, 3), [0, 0, 255, 255], "opaque red = BGRA at top-left of rect");
        assert_eq!(px(5, 4), [0, 0, 255, 255]);
        assert_eq!(px(6, 5), [255, 255, 255, 255], "outside stays background");
        assert_eq!(px(1, 3), [255, 255, 255, 255]);
    }

    #[test]
    fn damage_rect_only_touches_that_area() {
        let mut buf = vec![0u8; 16 * 8 * 4];
        let mut r = SoftRenderer::new(buf.as_mut_ptr(), 16, 8);
        white_tex(&mut r);
        let mut mesh = Mesh::default();
        mesh.texture_id = TextureId::Managed(0);
        mesh.add_colored_rect(
            Rect::from_min_max(pos2(0.0, 0.0), pos2(16.0, 8.0)),
            Color32::from_rgb(0, 0, 255),
        );
        let prim = ClippedPrimitive {
            clip_rect: Rect::from_min_max(pos2(0.0, 0.0), pos2(16.0, 8.0)),
            primitive: Primitive::Mesh(mesh),
        };
        r.render(&[prim], 1.0, [255, 255, 255], Some([4, 2, 4, 2]), 1);
        let px = |x: usize, y: usize| -> [u8; 4] {
            let o = (y * 16 + x) * 4;
            [buf[o], buf[o + 1], buf[o + 2], buf[o + 3]]
        };
        assert_eq!(px(4, 2), [255, 0, 0, 255], "damage area repainted blue->BGRA");
        assert_eq!(px(7, 3), [255, 0, 0, 255]);
        assert_eq!(px(3, 2), [0, 0, 0, 0], "outside damage untouched");
        assert_eq!(px(8, 2), [0, 0, 0, 0]);
    }

    #[test]
    fn patch_cache_matches_direct_bilinear_path() {
        let (w, h) = (40usize, 40usize);
        let mut buf_a = vec![0u8; w * h * 4];
        let mut buf_b = vec![0u8; w * h * 4];
        let mut ra = SoftRenderer::new(buf_a.as_mut_ptr(), w as i32, h as i32);
        let mut rb = SoftRenderer::new(buf_b.as_mut_ptr(), w as i32, h as i32);
        rb.no_patches = true;
        // 3x3 alpha-mask texture with varying coverage so bilinear shows.
        let cov = [10u8, 40, 90, 160, 220, 250, 30, 70, 200];
        let mut delta = TexturesDelta::default();
        delta.push(
            TextureId::Managed(1),
            egui::epaint::ImageDelta {
                image: egui::ImageData::Color(std::sync::Arc::new(egui::ColorImage {
                    size: [3, 3],
                    source_size: egui::vec2(3.0, 3.0),
                    pixels: cov
                        .iter()
                        .map(|&v| Color32::from_rgba_premultiplied(v, v, v, v))
                        .collect(),
                })),
                pos: None,
                options: egui::TextureOptions::LINEAR,
            },
        );
        ra.apply_textures(&delta);
        rb.apply_textures(&delta);
        let mut mesh = Mesh::default();
        mesh.texture_id = TextureId::Managed(1);
        mesh.add_rect_with_uv(
            Rect::from_min_max(pos2(3.3, 2.2), pos2(15.7, 17.4)),
            Rect::from_min_max(pos2(0.0, 0.0), pos2(1.0, 1.0)),
            Color32::from_rgba_unmultiplied(30, 120, 200, 180),
        );
        let prim = ClippedPrimitive {
            clip_rect: Rect::from_min_max(pos2(0.0, 0.0), pos2(40.0, 40.0)),
            primitive: Primitive::Mesh(mesh),
        };
        ra.render(&[prim.clone()], 1.0, [255, 255, 255], None, 1);
        rb.render(&[prim.clone()], 1.0, [255, 255, 255], None, 1);
        assert_eq!(buf_a, buf_b, "patch path must match the direct sampling path");
        // Second frame comes from the cache and must still match.
        let mut buf_c = vec![0u8; w * h * 4];
        let mut rc = SoftRenderer::new(buf_c.as_mut_ptr(), w as i32, h as i32);
        rc.apply_textures(&delta);
        rc.render(&[prim.clone()], 1.0, [255, 255, 255], None, 1);
        rc.render(&[prim], 1.0, [255, 255, 255], None, 1);
        assert!(!rc.patches.lock().unwrap().is_empty(), "patch was cached");
        let tinted = buf_a.chunks_exact(4).any(|p| p != [255, 255, 255, 255]);
        assert!(tinted, "quad must have painted something");
    }

    #[test]
    #[ignore]
    fn raster_bench() {
        let (w, h) = (1920usize, 1057usize);
        let ctx = egui::Context::default();
        let mut buf = vec![0u8; w * h * 4];
        let mut r = SoftRenderer::new(buf.as_mut_ptr(), w as i32, h as i32);
        let run = |ctx: &egui::Context, r: &mut SoftRenderer| -> f64 {
            let input = egui::RawInput {
                screen_rect: Some(Rect::from_min_size(pos2(0.0, 0.0), egui::vec2(w as f32, h as f32))),
                ..Default::default()
            };
            let out = ctx.run_ui(input, |ui| {
                egui::CentralPanel::no_frame().show(ui, |ui| {
                    for row in 0..36 {
                        let mut line = String::new();
                        for col in 0..16 {
                            line.push_str(&format!("valor {row}-{col} texto "));
                        }
                        ui.painter().text(
                            pos2(60.0, 40.0 + row as f32 * 24.0),
                            egui::Align2::LEFT_TOP,
                            line,
                            egui::FontId::monospace(12.0),
                            Color32::BLACK,
                        );
                    }
                });
            });
            r.apply_textures(&out.textures_delta);
            let prims = ctx.tessellate(out.shapes, out.pixels_per_point);
            let t = std::time::Instant::now();
            r.render(&prims, 1.0, [255, 255, 255], None, 1);
            t.elapsed().as_secs_f64() * 1000.0
        };
        for _ in 0..5 {
            run(&ctx, &mut r);
        }
        let mut times = Vec::new();
        for _ in 0..30 {
            times.push(run(&ctx, &mut r));
        }
        let t = std::time::Instant::now();
        for _ in 0..30 {
            r.render(&[], 1.0, [255, 255, 255], None, 1);
        }
        println!("fill-only avg {:.2} ms", t.elapsed().as_secs_f64() * 1000.0 / 30.0);
        // shape stats of one frame
        let input = egui::RawInput {
            screen_rect: Some(Rect::from_min_size(pos2(0.0, 0.0), egui::vec2(w as f32, h as f32))),
            ..Default::default()
        };
        let out = ctx.run_ui(input, |ui| {
            egui::CentralPanel::no_frame().show(ui, |ui| {
                for row in 0..36 {
                    let mut line = String::new();
                    for col in 0..16 {
                        line.push_str(&format!("valor {row}-{col} texto "));
                    }
                    ui.painter().text(
                        pos2(60.0, 40.0 + row as f32 * 24.0),
                        egui::Align2::LEFT_TOP,
                        line,
                        egui::FontId::monospace(12.0),
                        Color32::BLACK,
                    );
                }
            });
        });
        let prims = ctx.tessellate(out.shapes, out.pixels_per_point);
        let mut nquad = 0; let mut ntri = 0; let mut nrect = 0;
        for p in &prims {
            if let Primitive::Mesh(mesh) = &p.primitive {
                let idx = &mesh.indices; let v = &mesh.vertices;
                let mut i = 0;
                while i + 6 <= idx.len() {
                    let (a,b,c) = (idx[i] as usize, idx[i+1] as usize, idx[i+2] as usize);
                    if idx[i+3] as usize == c && idx[i+4] as usize == b {
                        nquad += 1;
                        let (p0,p1,p2,p3) = (&v[a], &v[b], &v[c], &v[idx[i+5] as usize]);
                        if p0.pos.x == p2.pos.x && p1.pos.x == p3.pos.x && p0.pos.y == p1.pos.y && p2.pos.y == p3.pos.y && p1.pos.x > p0.pos.x && p2.pos.y > p0.pos.y { nrect += 1; }
                        i += 6;
                    } else { ntri += 1; i += 3; }
                }
                ntri += (idx.len() - i) / 3;
            }
        }
        println!("prims={} quads={} rect_quads={} tri_groups={}", prims.len(), nquad, nrect, ntri);
        times.sort_by(|a, b| a.partial_cmp(b).unwrap());
        println!(
            "soft raster 1920x1057 text-heavy: avg {:.2} ms, min {:.2}, max {:.2}",
            times.iter().sum::<f64>() / times.len() as f64,
            times[0],
            times[times.len() - 1]
        );
    }

    #[test]
    fn general_triangle_renders() {
        let mut buf = vec![0u8; 8 * 8 * 4];
        let mut r = SoftRenderer::new(buf.as_mut_ptr(), 8, 8);
        white_tex(&mut r);
        let mut mesh = Mesh::default();
        mesh.texture_id = TextureId::Managed(0);
        let v = |x: f32, y: f32| Vertex {
            pos: pos2(x, y),
            uv: pos2(0.0, 0.0),
            color: Color32::from_rgb(0, 255, 0),
        };
        mesh.vertices = vec![v(0.0, 0.0), v(8.0, 0.0), v(8.0, 8.0)];
        mesh.indices = vec![0, 1, 2];
        let prim = ClippedPrimitive {
            clip_rect: Rect::from_min_max(pos2(0.0, 0.0), pos2(8.0, 8.0)),
            primitive: Primitive::Mesh(mesh),
        };
        r.render(&[prim], 1.0, [0, 0, 0], None, 1);
        let px = |x: usize, y: usize| -> [u8; 4] {
            let o = (y * 8 + x) * 4;
            [buf[o], buf[o + 1], buf[o + 2], buf[o + 3]]
        };
        assert_eq!(px(7, 0), [0, 255, 0, 255], "inside triangle green");
        assert_eq!(px(0, 7), [0, 0, 0, 255], "outside triangle background");
    }
}
