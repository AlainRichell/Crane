//! CPU renderer that rasterizes egui's tessellated meshes straight into the
//! window's GDI DIB (top-down BGRA, alpha 255). It replaces the GPU present
//! path: glReadPixels on ANGLE cost 3-5 ms per frame even for tiny rects (GPU
//! sync + staging copy), while text/rect quads rasterize in ~1-2 ms on the
//! CPU and a partial frame only redraws its damage rectangle.

use eframe::egui::{self, epaint::Primitive, ClippedPrimitive, Color32, TextureId, TexturesDelta};
use std::collections::HashMap;

pub struct SoftRenderer {
    /// DIB bits owned by the GDI surface; must stay valid until `set_target`.
    pixels: *mut u8,
    width: i32,
    height: i32,
    textures: HashMap<u64, Texture>,
}

struct Texture {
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
struct Canvas {
    pixels: *mut u8,
    width: i32,
}

impl Canvas {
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
                    px[0] = (u32::from(rgba[2]) + (u32::from(px[0]) * inv + 127) / 255) as u8;
                    px[1] = (u32::from(rgba[1]) + (u32::from(px[1]) * inv + 127) / 255) as u8;
                    px[2] = (u32::from(rgba[0]) + (u32::from(px[2]) * inv + 127) / 255) as u8;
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
        let uv = [
            [p0.uv.x, p0.uv.y],
            [p1.uv.x, p1.uv.y],
            [p2.uv.x, p2.uv.y],
            [p3.uv.x, p3.uv.y],
        ];
        let solid_uv = p0.uv == p1.uv && p0.uv == p2.uv && p0.uv == p3.uv;
        let solid_col = p0.color == p1.color && p0.color == p2.color && p0.color == p3.color;
        let stride = self.width as usize * 4;

        if solid_uv && solid_col {
            let t = sample(tex, p0.uv.x, p0.uv.y);
            let c = cols[0];
            let r = (c[0] * f32::from(t[0]) * (1.0 / 255.0)).round() as u32;
            let g = (c[1] * f32::from(t[1]) * (1.0 / 255.0)).round() as u32;
            let b = (c[2] * f32::from(t[2]) * (1.0 / 255.0)).round() as u32;
            let a = (c[3] * f32::from(t[3]) * (1.0 / 255.0)).round() as u32;
            if a == 0 {
                return true;
            }
            unsafe {
                if a == 255 {
                    let packed = (255u32 << 24) | (r.min(255) << 16) | (g.min(255) << 8) | b.min(255);
                    for y in iy0 as usize..iy1 as usize {
                        let row = std::slice::from_raw_parts_mut(
                            self.pixels.add(y * stride + ix0 as usize * 4),
                            (ix1 - ix0) as usize * 4,
                        );
                        let words = std::slice::from_raw_parts_mut(
                            row.as_mut_ptr() as *mut u32,
                            row.len() / 4,
                        );
                        words.fill(packed);
                    }
                } else {
                    let inv = 255 - a;
                    for y in iy0 as usize..iy1 as usize {
                        let row = std::slice::from_raw_parts_mut(
                            self.pixels.add(y * stride + ix0 as usize * 4),
                            (ix1 - ix0) as usize * 4,
                        );
                        for px in row.chunks_exact_mut(4) {
                            px[0] =
                                (b + (u32::from(px[0]) * inv + 127) / 255).min(255) as u8;
                            px[1] =
                                (g + (u32::from(px[1]) * inv + 127) / 255).min(255) as u8;
                            px[2] =
                                (r + (u32::from(px[2]) * inv + 127) / 255).min(255) as u8;
                            px[3] = 255;
                        }
                    }
                }
            }
            return true;
        }

        if solid_col {
            self.quad_solid_color(tex, &cols[0], &uv, [x0f, y0f, x1f, y1f], [ix0, iy0, ix1, iy1]);
            return true;
        }

        for y in iy0..iy1 {
            let sy = (y as f32 + 0.5 - y0f) * inv_h;
            // Interpolate along the left edge (p0->p3) and right edge (p1->p2).
            let mut row_uv_l = [lerp(uv[0][0], uv[2][0], sy), lerp(uv[0][1], uv[2][1], sy)];
            let row_uv_r = [lerp(uv[1][0], uv[3][0], sy), lerp(uv[1][1], uv[3][1], sy)];
            let mut du = (row_uv_r[0] - row_uv_l[0]) * inv_w;
            let mut dv = (row_uv_r[1] - row_uv_l[1]) * inv_w;
            let mut row_c_l = [
                lerp(cols[0][0], cols[2][0], sy),
                lerp(cols[0][1], cols[2][1], sy),
                lerp(cols[0][2], cols[2][2], sy),
                lerp(cols[0][3], cols[2][3], sy),
            ];
            let row_c_r = [
                lerp(cols[1][0], cols[3][0], sy),
                lerp(cols[1][1], cols[3][1], sy),
                lerp(cols[1][2], cols[3][2], sy),
                lerp(cols[1][3], cols[3][3], sy),
            ];
            let mut dc = [
                (row_c_r[0] - row_c_l[0]) * inv_w,
                (row_c_r[1] - row_c_l[1]) * inv_w,
                (row_c_r[2] - row_c_l[2]) * inv_w,
                (row_c_r[3] - row_c_l[3]) * inv_w,
            ];
            // Advance from the rect's left edge to the first clipped pixel.
            let skip = ix0 as f32 + 0.5 - x0f;
            row_uv_l[0] += du * skip;
            row_uv_l[1] += dv * skip;
            for k in 0..4 {
                row_c_l[k] += dc[k] * skip;
            }
            let _ = (&mut du, &mut dv, &mut dc);
            for x in ix0..ix1 {
                let t = sample(tex, row_uv_l[0], row_uv_l[1]);
                let r = (row_c_l[0] * f32::from(t[0]) * (1.0 / 255.0)).round() as u32;
                let g = (row_c_l[1] * f32::from(t[1]) * (1.0 / 255.0)).round() as u32;
                let b = (row_c_l[2] * f32::from(t[2]) * (1.0 / 255.0)).round() as u32;
                let a = (row_c_l[3] * f32::from(t[3]) * (1.0 / 255.0)).round() as u32;
                unsafe {
                    let dst = self.pixels.add(y as usize * stride + x as usize * 4);
                    blend(dst, r, g, b, a.min(255));
                }
                row_uv_l[0] += du;
                row_uv_l[1] += dv;
                for k in 0..4 {
                    row_c_l[k] += dc[k];
                }
            }
        }
        true
    }

    /// Textured axis-aligned quad with one constant vertex colour (glyphs, lines,
    /// most fills): integer bilinear with the v-axis terms hoisted per row.
    #[allow(clippy::too_many_arguments)]
    fn quad_solid_color(
        &self,
        tex: &Texture,
        col: &[f32; 4],
        uv: &[[f32; 2]; 4],
        bounds: [f32; 4],
        px: [i32; 4],
    ) {
        let [x0f, y0f, x1f, y1f] = bounds;
        let [ix0, iy0, ix1, iy1] = px;
        let inv_w = 1.0 / (x1f - x0f);
        let inv_h = 1.0 / (y1f - y0f);
        let c = [
            col[0].round().clamp(0.0, 255.0) as u32,
            col[1].round().clamp(0.0, 255.0) as u32,
            col[2].round().clamp(0.0, 255.0) as u32,
            col[3].round().clamp(0.0, 255.0) as u32,
        ];
        if c[3] == 0 {
            return;
        }
        let tw = tex.w as i32;
        let th = tex.h as i32;
        if tw == 0 || th == 0 {
            return;
        }
        let stride = self.width as usize * 4;
        for y in iy0..iy1 {
            let sy = (y as f32 + 0.5 - y0f) * inv_h;
            let ul = lerp(uv[0][0], uv[2][0], sy);
            let vl = lerp(uv[0][1], uv[2][1], sy);
            let ur = lerp(uv[1][0], uv[3][0], sy);
            let vr = lerp(uv[1][1], uv[3][1], sy);
            let step_u = (ur - ul) * inv_w;
            let step_v = (vr - vl) * inv_w;
            let start = ix0 as f32 + 0.5 - x0f;
            let mut u = ul + step_u * start;
            let mut v = vl + step_v * start;
            let v_fixed = step_v == 0.0;

            // Hoist the vertical bilinear terms when v is constant along the row.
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
            let base = unsafe { self.pixels.add(y as usize * stride + ix0 as usize * 4) };
            let count = (ix1 - ix0) as usize;
            for i in 0..count {
                let t;
                if !tex.linear {
                    let x = ((u * tex.w as f32).floor() as i32).clamp(0, tw - 1) as usize;
                    let yy = ((v * tex.h as f32).floor() as i32).clamp(0, th - 1) as usize;
                    t = tex.px[yy * tw as usize + x].to_array();
                } else {
                    let sx = u * tw as f32 - 0.5;
                    let x0fl = sx.floor();
                    let fx = ((sx - x0fl) * 256.0) as u32;
                    let wx0 = 256 - fx;
                    let x0 = (x0fl as i32).clamp(0, tw - 1) as usize;
                    let x1 = ((x0fl as i32) + 1).clamp(0, tw - 1) as usize;
                    let (ya, yb, wa, wb) = if v_fixed {
                        (row_y[0], row_y[1], row_w[0], row_w[1])
                    } else {
                        let sy2 = v * th as f32 - 0.5;
                        let y0f2 = sy2.floor();
                        let fy = ((sy2 - y0f2) * 256.0) as u32;
                        let y0 = (y0f2 as i32).clamp(0, th - 1) as usize;
                        let y1 = ((y0f2 as i32) + 1).clamp(0, th - 1) as usize;
                        (y0, y1, 256 - fy, fy)
                    };
                    let w = tw as usize;
                    if tex.alpha_mask {
                        // Font atlas: single coverage channel (r == g == b == a).
                        let a8 = unsafe {
                            let px = tex.px.as_slice();
                            let a00 = u32::from((*px.get_unchecked(ya * w + x0)).to_array()[3]);
                            let a10 = u32::from((*px.get_unchecked(ya * w + x1)).to_array()[3]);
                            let a01 = u32::from((*px.get_unchecked(yb * w + x0)).to_array()[3]);
                            let a11 = u32::from((*px.get_unchecked(yb * w + x1)).to_array()[3]);
                            let top = a00 * wx0 + a10 * fx;
                            let bot = a01 * wx0 + a11 * fx;
                            ((top * wa + bot * wb) + 32768) >> 16
                        };
                        t = [a8 as u8; 4];
                    } else {
                        let p00 = tex.px[ya * w + x0].to_array();
                        let p10 = tex.px[ya * w + x1].to_array();
                        let p01 = tex.px[yb * w + x0].to_array();
                        let p11 = tex.px[yb * w + x1].to_array();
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
                    let r = (c[0] * u32::from(t[0]) + 128) >> 8;
                    let g = (c[1] * u32::from(t[1]) + 128) >> 8;
                    let b = (c[2] * u32::from(t[2]) + 128) >> 8;
                    let a = (c[3] * u32::from(t[3]) + 128) >> 8;
                    unsafe {
                        let d = base.add(i * 4);
                        if a >= 255 {
                            *d = b.min(255) as u8;
                            *d.add(1) = g.min(255) as u8;
                            *d.add(2) = r.min(255) as u8;
                            *d.add(3) = 255;
                        } else {
                            let inv = 255 - a;
                            *d = ((b + (u32::from(*d) * inv + 127) / 255).min(255)) as u8;
                            *d.add(1) =
                                (g + (u32::from(*d.add(1)) * inv + 127) / 255).min(255) as u8;
                            *d.add(2) =
                                (r + (u32::from(*d.add(2)) * inv + 127) / 255).min(255) as u8;
                            *d.add(3) = 255;
                        }
                    }
                }
                u += step_u;
                v += step_v;
            }
        }
    }

    fn draw_triangle(
        &self,
        tex: &Texture,
        v0: &egui::epaint::Vertex,
        v1: &egui::epaint::Vertex,
        v2: &egui::epaint::Vertex,
        ppp: f32,
        clip: [i32; 4],
    ) {
        let x0 = v0.pos.x * ppp;
        let y0 = v0.pos.y * ppp;
        let x1 = v1.pos.x * ppp;
        let y1 = v1.pos.y * ppp;
        let x2 = v2.pos.x * ppp;
        let y2 = v2.pos.y * ppp;
        let area = (x1 - x0) * (y2 - y0) - (x2 - x0) * (y1 - y0);
        if area == 0.0 || !area.is_finite() {
            return;
        }
        let min_x = x0.min(x1).min(x2).floor() as i32;
        let max_x = x0.max(x1).max(x2).ceil() as i32;
        let min_y = y0.min(y1).min(y2).floor() as i32;
        let max_y = y0.max(y1).max(y2).ceil() as i32;
        let ix0 = min_x.max(clip[0]);
        let ix1 = max_x.min(clip[2]);
        let iy0 = min_y.max(clip[1]);
        let iy1 = max_y.min(clip[3]);
        if ix0 >= ix1 || iy0 >= iy1 {
            return;
        }
        let inv_area = 1.0 / area;
        let c0 = color_f(v0.color);
        let c1 = color_f(v1.color);
        let c2 = color_f(v2.color);
        let stride = self.width as usize * 4;
        for y in iy0..iy1 {
            let py = y as f32 + 0.5;
            for x in ix0..ix1 {
                let px = x as f32 + 0.5;
                // Barycentric weights (all >= 0 inside, adjusted for winding).
                let w0 = ((x1 - px) * (y2 - py) - (x2 - px) * (y1 - py)) * inv_area;
                let w1 = ((x2 - px) * (y0 - py) - (x0 - px) * (y2 - py)) * inv_area;
                let w2 = 1.0 - w0 - w1;
                if w0 < -1e-4 || w1 < -1e-4 || w2 < -1e-4 {
                    continue;
                }
                let u = w0 * v0.uv.x + w1 * v1.uv.x + w2 * v2.uv.x;
                let v = w0 * v0.uv.y + w1 * v1.uv.y + w2 * v2.uv.y;
                let t = sample(tex, u, v);
                let r = ((w0 * c0[0] + w1 * c1[0] + w2 * c2[0]) * f32::from(t[0]) * (1.0 / 255.0))
                    .round() as u32;
                let g = ((w0 * c0[1] + w1 * c1[1] + w2 * c2[1]) * f32::from(t[1]) * (1.0 / 255.0))
                    .round() as u32;
                let b = ((w0 * c0[2] + w1 * c1[2] + w2 * c2[2]) * f32::from(t[2]) * (1.0 / 255.0))
                    .round() as u32;
                let a = ((w0 * c0[3] + w1 * c1[3] + w2 * c2[3]) * f32::from(t[3]) * (1.0 / 255.0))
                    .round() as u32;
                unsafe {
                    let dst = self.pixels.add(y as usize * stride + x as usize * 4);
                    blend(dst, r, g, b, a.min(255));
                }
            }
        }
    }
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
                let mask_ok = image
                    .pixels
                    .iter()
                    .all(|c| {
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
    pub fn render(
        &mut self,
        primitives: &[ClippedPrimitive],
        pixels_per_point: f32,
        clear: [u8; 3],
        damage: Option<[i32; 4]>,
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
        let damage_rect = [dx0, dy0, dx1, dy1];
        let canvas = Canvas {
            pixels: self.pixels,
            width: self.width,
        };
        canvas.fill_rect(damage_rect, [clear[0], clear[1], clear[2], 255]);

        for prim in primitives {
            let clip = prim.clip_rect;
            let cx0 = (clip.min.x * pixels_per_point).floor() as i32;
            let cy0 = (clip.min.y * pixels_per_point).floor() as i32;
            let cx1 = (clip.max.x * pixels_per_point).ceil() as i32;
            let cy1 = (clip.max.y * pixels_per_point).ceil() as i32;
            let rect = [
                cx0.max(dx0),
                cy0.max(dy0),
                cx1.min(dx1),
                cy1.min(dy1),
            ];
            if rect[0] >= rect[2] || rect[1] >= rect[3] {
                continue;
            }
            let Primitive::Mesh(mesh) = &prim.primitive else {
                continue;
            };
            if let Some(tex) = self.textures.get(&tex_key(mesh.texture_id)) {
                canvas.draw_mesh(tex, mesh, pixels_per_point, rect);
            }
        }
    }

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

/// Premultiplied "source over" into a BGRA byte pixel (alpha forced to 255).
#[inline]
fn blend(dst: *mut u8, r: u32, g: u32, b: u32, a: u32) {
    if a == 0 {
        return;
    }
    unsafe {
        if a >= 255 {
            *dst = b.min(255) as u8;
            *dst.add(1) = g.min(255) as u8;
            *dst.add(2) = r.min(255) as u8;
            *dst.add(3) = 255;
            return;
        }
        let inv = 255 - a;
        *dst = (b + (u32::from(*dst) * inv + 127) / 255).min(255) as u8;
        *dst.add(1) = (g + (u32::from(*dst.add(1)) * inv + 127) / 255).min(255) as u8;
        *dst.add(2) = (r + (u32::from(*dst.add(2)) * inv + 127) / 255).min(255) as u8;
        *dst.add(3) = 255;
    }
}

/// Bilinear (or nearest) sample; texture pixels are premultiplied sRGBA.
#[inline]
fn sample(tex: &Texture, u: f32, v: f32) -> [u8; 4] {
    if tex.w == 0 || tex.h == 0 {
        return [255, 255, 255, 255];
    }
    let w = tex.w as i32;
    let h = tex.h as i32;
    if !tex.linear {
        let x = ((u * tex.w as f32).floor() as i32).clamp(0, w - 1);
        let y = ((v * tex.h as f32).floor() as i32).clamp(0, h - 1);
        return tex.px[(y * w + x) as usize].to_array();
    }
    let sx = u * tex.w as f32 - 0.5;
    let sy = v * tex.h as f32 - 0.5;
    let x0f = sx.floor();
    let y0f = sy.floor();
    let fx = sx - x0f;
    let fy = sy - y0f;
    let x0 = (x0f as i32).clamp(0, w - 1);
    let x1 = ((x0f as i32) + 1).clamp(0, w - 1);
    let y0 = (y0f as i32).clamp(0, h - 1);
    let y1 = ((y0f as i32) + 1).clamp(0, h - 1);
    let p00 = tex.px[(y0 * w + x0) as usize].to_array();
    let p10 = tex.px[(y0 * w + x1) as usize].to_array();
    let p01 = tex.px[(y1 * w + x0) as usize].to_array();
    let p11 = tex.px[(y1 * w + x1) as usize].to_array();
    let mut out = [0u8; 4];
    for k in 0..4 {
        let top = f32::from(p00[k]) + (f32::from(p10[k]) - f32::from(p00[k])) * fx;
        let bot = f32::from(p01[k]) + (f32::from(p11[k]) - f32::from(p01[k])) * fx;
        out[k] = (top + (bot - top) * fy).round().clamp(0.0, 255.0) as u8;
    }
    out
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
        r.render(&[prim], 1.0, [255, 255, 255], None);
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
        r.render(&[prim], 1.0, [255, 255, 255], Some([4, 2, 4, 2]));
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
            r.render(&prims, 1.0, [255, 255, 255], None);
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
            r.render(&[], 1.0, [255, 255, 255], None);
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
        r.render(&[prim], 1.0, [0, 0, 0], None);
        let px = |x: usize, y: usize| -> [u8; 4] {
            let o = (y * 8 + x) * 4;
            [buf[o], buf[o + 1], buf[o + 2], buf[o + 3]]
        };
        assert_eq!(px(7, 0), [0, 255, 0, 255], "inside triangle green");
        assert_eq!(px(0, 7), [0, 0, 0, 255], "outside triangle background");
    }
}
