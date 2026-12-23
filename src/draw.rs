//! Words and lines on RGB pictures without any graphics library: the coordinate grid of a place,
//! numbers of mosaic cells, the date on a film. A 5x7 font: digits, capital letters, a few signs.

/// Rows of a glyph, low 5 bits, leftmost pixel = bit 4.
fn glyph(c: char) -> [u8; 7] {
    match c.to_ascii_uppercase() {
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
        'A' => [0x0E, 0x11, 0x11, 0x1F, 0x11, 0x11, 0x11],
        'B' => [0x1E, 0x11, 0x11, 0x1E, 0x11, 0x11, 0x1E],
        'C' => [0x0E, 0x11, 0x10, 0x10, 0x10, 0x11, 0x0E],
        'D' => [0x1C, 0x12, 0x11, 0x11, 0x11, 0x12, 0x1C],
        'E' => [0x1F, 0x10, 0x10, 0x1E, 0x10, 0x10, 0x1F],
        'F' => [0x1F, 0x10, 0x10, 0x1E, 0x10, 0x10, 0x10],
        'G' => [0x0E, 0x11, 0x10, 0x17, 0x11, 0x11, 0x0F],
        'H' => [0x11, 0x11, 0x11, 0x1F, 0x11, 0x11, 0x11],
        'I' => [0x0E, 0x04, 0x04, 0x04, 0x04, 0x04, 0x0E],
        'J' => [0x07, 0x02, 0x02, 0x02, 0x02, 0x12, 0x0C],
        'K' => [0x11, 0x12, 0x14, 0x18, 0x14, 0x12, 0x11],
        'L' => [0x10, 0x10, 0x10, 0x10, 0x10, 0x10, 0x1F],
        'M' => [0x11, 0x1B, 0x15, 0x15, 0x11, 0x11, 0x11],
        'N' => [0x11, 0x11, 0x19, 0x15, 0x13, 0x11, 0x11],
        'O' => [0x0E, 0x11, 0x11, 0x11, 0x11, 0x11, 0x0E],
        'P' => [0x1E, 0x11, 0x11, 0x1E, 0x10, 0x10, 0x10],
        'R' => [0x1E, 0x11, 0x11, 0x1E, 0x14, 0x12, 0x11],
        'S' => [0x0F, 0x10, 0x10, 0x0E, 0x01, 0x01, 0x1E],
        'T' => [0x1F, 0x04, 0x04, 0x04, 0x04, 0x04, 0x04],
        'U' => [0x11, 0x11, 0x11, 0x11, 0x11, 0x11, 0x0E],
        'V' => [0x11, 0x11, 0x11, 0x11, 0x11, 0x0A, 0x04],
        'W' => [0x11, 0x11, 0x11, 0x15, 0x15, 0x15, 0x0A],
        'X' => [0x11, 0x11, 0x0A, 0x04, 0x0A, 0x11, 0x11],
        'Y' => [0x11, 0x11, 0x11, 0x0A, 0x04, 0x04, 0x04],
        '-' => [0, 0, 0, 0x1F, 0, 0, 0],
        ':' => [0, 0x0C, 0x0C, 0, 0x0C, 0x0C, 0],
        '.' => [0, 0, 0, 0, 0, 0x0C, 0x0C],
        _ => [0; 7],
    }
}

/// An RGB picture that can be drawn on. Everything outside its edges is ignored.
pub struct Canvas<'a> {
    pub px: &'a mut [u8],
    pub w: usize,
    pub h: usize,
}

impl Canvas<'_> {
    pub fn rect(&mut self, x: usize, y: usize, w: usize, h: usize, c: [u8; 3]) {
        for yy in y..(y + h).min(self.h) {
            for xx in x..(x + w).min(self.w) {
                let i = (yy * self.w + xx) * 3;
                self.px[i..i + 3].copy_from_slice(&c);
            }
        }
    }

    /// Mixes a colour over the area; `a` is its share in 1/256.
    pub fn tint(&mut self, x: usize, y: usize, w: usize, h: usize, c: [u8; 3], a: u32) {
        for yy in y..(y + h).min(self.h) {
            for xx in x..(x + w).min(self.w) {
                let i = (yy * self.w + xx) * 3;
                for k in 0..3 {
                    self.px[i + k] = ((self.px[i + k] as u32 * (256 - a) + c[k] as u32 * a) >> 8) as u8;
                }
            }
        }
    }

    /// Text on a black plate; returns its width.
    pub fn label(&mut self, x: usize, y: usize, s: usize, text: &str, c: [u8; 3]) -> usize {
        let w = text_width(text, s) + 2 * s;
        self.tint(x, y, w, 9 * s, [0, 0, 0], 200);
        self.text(x + s, y + s, s, text, c);
        w
    }

    pub fn text(&mut self, x: usize, y: usize, s: usize, text: &str, c: [u8; 3]) {
        for (n, ch) in text.chars().enumerate() {
            for (r, bits) in glyph(ch).iter().enumerate() {
                for k in 0..5 {
                    if bits >> (4 - k) & 1 == 1 {
                        self.rect(x + (n * 6 + k) * s, y + r * s, s, s, c);
                    }
                }
            }
        }
    }

    /// Copies an RGB picture `w` wide to (x, y).
    pub fn paste(&mut self, src: &[u8], w: usize, x: usize, y: usize) {
        for (r, row) in src.chunks_exact(w * 3).enumerate() {
            if y + r >= self.h || x >= self.w {
                break;
            }
            let n = w.min(self.w - x) * 3;
            let i = ((y + r) * self.w + x) * 3;
            self.px[i..i + n].copy_from_slice(&row[..n]);
        }
    }
}

pub fn text_width(text: &str, s: usize) -> usize {
    (text.chars().count() * 6).saturating_sub(1) * s
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn drawing_stays_inside_the_picture() {
        let mut px = vec![10u8; 40 * 20 * 3];
        let mut c = Canvas { px: &mut px, w: 40, h: 20 };
        c.label(30, 15, 2, "2022-08-14", [255, 255, 0]);
        c.paste(&[7u8; 16 * 16 * 3], 16, 34, 12);
        c.rect(0, 0, 2, 2, [1, 2, 3]);
        assert_eq!(&px[..3], &[1, 2, 3]);
        assert_eq!(px[(19 * 40 + 39) * 3], 7);
        assert_eq!(text_width("A1", 3), 33);
    }
}
