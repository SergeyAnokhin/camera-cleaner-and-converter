//! Tiny drawing on RGB buffers for the pictures of a package (a film strip of frames, a similarity graph, the
//! "ghost" of two frames). Same approach as `grid.rs`: raw RGB buffers, ffmpeg turns them into JPEG. No image library.
//! The font is a 5x7 bitmap with only the characters the labels need (digits, a few letters, `-+:.% `).

pub struct Canvas {
    pub w: usize,
    pub h: usize,
    pub px: Vec<u8>,
}

pub type Rgb = [u8; 3];

/// One row per byte (low 5 bits, leftmost pixel = bit 4). Unknown characters are drawn as a blank.
fn glyph(c: char) -> [u8; 7] {
    match c {
        '0' => [0x0E, 0x11, 0x13, 0x15, 0x19, 0x11, 0x0E],
        '1' => [0x04, 0x0C, 0x04, 0x04, 0x04, 0x04, 0x0E],
        '2' => [0x0E, 0x11, 0x01, 0x02, 0x04, 0x08, 0x1F],
        '3' => [0x1F, 0x02, 0x04, 0x02, 0x01, 0x11, 0x0E],
        '4' => [0x02, 0x06, 0x0A, 0x12, 0x1F, 0x02, 0x02],
        '5' => [0x1F, 0x10, 0x1E, 0x01, 0x01, 0x11, 0x0E],
        '6' => [0x06, 0x08, 0x10, 0x1E, 0x11, 0x11, 0x0E],
        '7' => [0x1F, 0x01, 0x02, 0x04, 0x08, 0x08, 0x08],
        '8' => [0x0E, 0x11, 0x11, 0x0E, 0x11, 0x11, 0x0E],
        '9' => [0x0E, 0x11, 0x11, 0x0F, 0x01, 0x02, 0x0C],
        'a' => [0x00, 0x00, 0x0E, 0x01, 0x0F, 0x11, 0x0F],
        'b' => [0x10, 0x10, 0x16, 0x19, 0x11, 0x11, 0x1E],
        'c' => [0x00, 0x00, 0x0E, 0x10, 0x10, 0x11, 0x0E],
        'e' => [0x00, 0x00, 0x0E, 0x11, 0x1F, 0x10, 0x0E],
        'm' => [0x00, 0x00, 0x1A, 0x15, 0x15, 0x11, 0x11],
        '-' => [0x00, 0x00, 0x00, 0x1F, 0x00, 0x00, 0x00],
        '+' => [0x00, 0x04, 0x04, 0x1F, 0x04, 0x04, 0x00],
        ':' => [0x00, 0x04, 0x00, 0x00, 0x00, 0x04, 0x00],
        '.' => [0x00, 0x00, 0x00, 0x00, 0x00, 0x0C, 0x0C],
        '%' => [0x19, 0x19, 0x02, 0x04, 0x08, 0x13, 0x13],
        _ => [0; 7],
    }
}

/// Width of a text in pixels at `scale` (6 columns per character, one is the gap).
pub fn text_width(s: &str, scale: usize) -> usize {
    s.chars().count() * 6 * scale
}

impl Canvas {
    pub fn new(w: usize, h: usize, bg: Rgb) -> Canvas {
        let mut px = vec![0u8; w * h * 3];
        for p in px.chunks_exact_mut(3) {
            p.copy_from_slice(&bg);
        }
        Canvas { w, h, px }
    }

    pub fn put(&mut self, x: i64, y: i64, c: Rgb) {
        if x >= 0 && y >= 0 && (x as usize) < self.w && (y as usize) < self.h {
            let i = (y as usize * self.w + x as usize) * 3;
            self.px[i..i + 3].copy_from_slice(&c);
        }
    }

    #[cfg(test)]
    pub fn get(&self, x: usize, y: usize) -> Rgb {
        let i = (y * self.w + x) * 3;
        [self.px[i], self.px[i + 1], self.px[i + 2]]
    }

    pub fn fill_rect(&mut self, x: i64, y: i64, w: usize, h: usize, c: Rgb) {
        for yy in 0..h as i64 {
            for xx in 0..w as i64 {
                self.put(x + xx, y + yy, c);
            }
        }
    }

    /// A frame of `t` pixels drawn inside the rectangle.
    pub fn rect(&mut self, x: i64, y: i64, w: usize, h: usize, t: usize, c: Rgb) {
        let t = t.min(w / 2).min(h / 2).max(1);
        self.fill_rect(x, y, w, t, c);
        self.fill_rect(x, y + h as i64 - t as i64, w, t, c);
        self.fill_rect(x, y, t, h, c);
        self.fill_rect(x + w as i64 - t as i64, y, t, h, c);
    }

    /// A line of `t` pixels (Bresenham with a square brush); `dash` > 0 draws only every other run of that many pixels.
    pub fn line(&mut self, x0: i64, y0: i64, x1: i64, y1: i64, t: usize, c: Rgb, dash: usize) {
        let (dx, dy) = ((x1 - x0).abs(), -(y1 - y0).abs());
        let (sx, sy) = (if x0 < x1 { 1 } else { -1 }, if y0 < y1 { 1 } else { -1 });
        let (mut x, mut y, mut err, mut n) = (x0, y0, dx + dy, 0usize);
        let r = (t as i64 - 1) / 2;
        loop {
            if dash == 0 || (n / dash) % 2 == 0 {
                self.fill_rect(x - r, y - r, t, t, c);
            }
            if x == x1 && y == y1 {
                break;
            }
            let e2 = 2 * err;
            if e2 >= dy {
                err += dy;
                x += sx;
            }
            if e2 <= dx {
                err += dx;
                y += sy;
            }
            n += 1;
        }
    }

    /// Text with its top-left corner at (x, y); `bg` paints a box behind it. Returns the width drawn.
    pub fn text(&mut self, x: i64, y: i64, s: &str, scale: usize, fg: Rgb, bg: Option<Rgb>) -> usize {
        let w = text_width(s, scale);
        if let Some(b) = bg {
            self.fill_rect(x - scale as i64, y - scale as i64, w + scale, 8 * scale + scale, b);
        }
        for (k, ch) in s.chars().enumerate() {
            let g = glyph(ch);
            for (r, bits) in g.iter().enumerate() {
                for col in 0..5 {
                    if bits >> (4 - col) & 1 == 1 {
                        self.fill_rect(x + ((k * 6 + col) * scale) as i64, y + (r * scale) as i64, scale, scale, fg);
                    }
                }
            }
        }
        w
    }

    /// Lays an RGB picture `sw` x `sh` with its top-left corner at (x, y).
    pub fn blit(&mut self, rgb: &[u8], sw: usize, sh: usize, x: i64, y: i64) {
        if rgb.len() < sw * sh * 3 {
            return;
        }
        for yy in 0..sh {
            for xx in 0..sw {
                let i = (yy * sw + xx) * 3;
                self.put(x + xx as i64, y + yy as i64, [rgb[i], rgb[i + 1], rgb[i + 2]]);
            }
        }
    }

    pub fn jpeg(&self, ffmpeg: &str) -> Result<Vec<u8>, String> {
        crate::grid::encode_jpeg(ffmpeg, &self.px, self.w, self.h)
    }
}

/// Two pictures of the same size laid over each other: red = the first (before), cyan = the second (after).
/// Where nothing moved the grey levels agree and the result is grey; a shift shows as red and cyan fringes.
pub fn ghost(before: &[u8], after: &[u8]) -> Vec<u8> {
    let n = before.len().min(after.len()) / 3;
    let grey = |p: &[u8]| (0.299 * p[0] as f32 + 0.587 * p[1] as f32 + 0.114 * p[2] as f32) as u8;
    let mut out = Vec::with_capacity(n * 3);
    for i in 0..n {
        let (a, b) = (grey(&before[i * 3..i * 3 + 3]), grey(&after[i * 3..i * 3 + 3]));
        out.extend_from_slice(&[a, b, b]);
    }
    out
}

/// Colours that stay apart: boundary `k` of a picture.
pub fn palette(k: usize) -> Rgb {
    const P: [Rgb; 8] = [[230, 60, 60], [240, 160, 30], [60, 190, 90], [60, 140, 240], [190, 90, 230], [30, 200, 200], [230, 210, 40], [240, 110, 170]];
    P[k % P.len()]
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn text_draws_pixels_in_its_box_only() {
        let mut c = Canvas::new(80, 20, [0, 0, 0]);
        let w = c.text(2, 2, "e12 b3", 1, [255, 255, 255], None);
        assert_eq!(w, 36);
        let lit = (0..20).flat_map(|y| (0..80).map(move |x| (x, y))).filter(|&(x, y)| c.get(x, y) == [255, 255, 255]).count();
        assert!(lit > 30, "{lit}");
        assert!((0..20).all(|y| (40..80).all(|x| c.get(x, y) == [0, 0, 0])), "nothing outside the text");
        // an unknown character is a blank, not a panic
        c.text(0, 0, "ж?", 2, [1, 2, 3], Some([9, 9, 9]));
    }

    #[test]
    fn lines_rectangles_and_blits_stay_inside_the_picture() {
        let mut c = Canvas::new(40, 30, [10, 10, 10]);
        c.line(0, 0, 39, 29, 1, [255, 0, 0], 0);
        assert_eq!(c.get(0, 0), [255, 0, 0]);
        assert_eq!(c.get(39, 29), [255, 0, 0]);
        c.line(-50, -50, 100, 100, 3, [0, 255, 0], 4); // far outside: clipped, no panic
        c.rect(5, 5, 10, 10, 2, [0, 0, 255]);
        assert_eq!((c.get(5, 5), c.get(14, 14), c.get(9, 9)), ([0, 0, 255], [0, 0, 255], c.get(9, 9)));
        assert_ne!(c.get(9, 9), [0, 0, 255], "the inside is not filled");
        c.blit(&[200u8; 4 * 4 * 3], 4, 4, 38, 28); // half outside
        assert_eq!(c.get(39, 29), [200, 200, 200]);
        c.blit(&[1u8; 5], 4, 4, 0, 0); // a short buffer is ignored
        let mut d = Canvas::new(10, 4, [0, 0, 0]);
        d.line(0, 1, 9, 1, 1, [255, 255, 255], 2);
        let on = (0..10).filter(|&x| d.get(x, 1) == [255, 255, 255]).count();
        assert!(on > 0 && on < 10, "a dashed line has gaps: {on}");
    }

    #[test]
    fn the_ghost_is_grey_without_a_shift_and_coloured_with_one() {
        let a: Vec<u8> = (0..30).flat_map(|i| [i * 8, i * 8, i * 8]).collect();
        let g = ghost(&a, &a);
        assert!(g.chunks(3).all(|p| p[0] == p[1] && p[1] == p[2]));
        let shifted: Vec<u8> = a.iter().skip(3).chain([0u8; 3].iter()).copied().collect();
        let g = ghost(&a, &shifted);
        assert!(g.chunks(3).any(|p| p[0] != p[1]), "a shift leaves coloured fringes");
        assert!(g.chunks(3).all(|p| p[1] == p[2]), "cyan = green and blue equal");
    }

    #[test]
    fn the_palette_repeats_but_neighbours_differ() {
        assert!((0..8).all(|k| palette(k) != palette(k + 1)));
        assert_eq!(palette(0), palette(8));
    }
}
