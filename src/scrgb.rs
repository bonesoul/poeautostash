//! Turns a picture captured off an HDR screen (16-bit float, linear scRGB) back into 8-bit sRGB pixels.
//!
//! On an HDR screen Windows composes everything in linear light with 1.0 at 80 nits, and puts SDR content (the
//! game) at the user's "SDR content brightness": white at, say, 200 nits is 2.5. Captured in 8 bits that is
//! clipped: greys come out lighter and bright ones white. Captured in 16-bit float nothing is lost: divided by the
//! screen's SDR white and put through the sRGB curve, an SDR pixel comes back as the game drew it.
//!
//! A value above SDR white (real HDR content, or what Windows' Auto HDR made of the game's highlights) becomes
//! white, as an SDR screen would show it.

/// scRGB's 1.0, in nits.
pub const REFERENCE_NITS: f64 = 80.0;

/// A value this far over SDR white counts as "over" in [`ScRgb::measure`] (rounding doesn't).
const OVER_WHITE: f32 = 1.02;

/// The lookup tables for one SDR white level: a half's 16 bits → the 8-bit sRGB value.
pub struct ScRgb {
    sdr_white_nits: f64,
    to_byte: Box<[u8; 65536]>,
    in_whites: Box<[f32; 65536]>,
}

impl ScRgb {
    /// `sdr_white_nits`: the screen's SDR white level (Windows' "SDR content brightness"), in nits.
    pub fn new(sdr_white_nits: f64) -> Self {
        let nits = if sdr_white_nits.is_finite() && sdr_white_nits >= 1.0 {
            sdr_white_nits
        } else {
            REFERENCE_NITS
        };
        let white = nits / REFERENCE_NITS;
        let mut to_byte = Box::new([0u8; 65536]);
        let mut in_whites = Box::new([0f32; 65536]);
        for bits in 0..=u16::MAX {
            let linear = half_to_f64(bits) / white;
            to_byte[bits as usize] = encode(linear);
            in_whites[bits as usize] = if linear.is_nan() { 0.0 } else { linear as f32 };
        }

        Self {
            sdr_white_nits: nits,
            to_byte,
            in_whites,
        }
    }

    /// The SDR white level this was made for.
    pub fn sdr_white_nits(&self) -> f64 {
        self.sdr_white_nits
    }

    /// A row of pixels: `rgba` as captured (four little-endian halves a pixel: red, green, blue, alpha) into `rgb`
    /// (three bytes a pixel).
    pub fn convert_row(&self, rgba: &[u8], rgb: &mut [u8]) {
        let table = &self.to_byte;
        for (from, to) in rgba
            .as_chunks::<8>()
            .0
            .iter()
            .zip(rgb.as_chunks_mut::<3>().0)
        {
            to[0] = table[u16::from_le_bytes([from[0], from[1]]) as usize];
            to[1] = table[u16::from_le_bytes([from[2], from[3]]) as usize];
            to[2] = table[u16::from_le_bytes([from[4], from[5]]) as usize];
        }
    }

    /// How far a row goes over SDR white: how many of its pixels have a channel over it, and the brightest channel
    /// (in whites). Nothing over it is an SDR picture; a lot is HDR content, or Auto HDR at work on the game.
    pub fn measure_row(&self, rgba: &[u8]) -> (usize, f32) {
        let table = &self.in_whites;
        let (mut over, mut brightest) = (0usize, 0f32);
        for px in rgba.as_chunks::<8>().0 {
            let r = table[u16::from_le_bytes([px[0], px[1]]) as usize];
            let g = table[u16::from_le_bytes([px[2], px[3]]) as usize];
            let b = table[u16::from_le_bytes([px[4], px[5]]) as usize];
            let most = r.max(g).max(b);
            over += usize::from(most > OVER_WHITE);
            brightest = brightest.max(most);
        }

        (over, brightest)
    }
}

/// Linear light (SDR white 1.0) as an 8-bit sRGB value: under black is black, over white is white.
pub fn encode(linear: f64) -> u8 {
    if linear.is_nan() || linear <= 0.0 {
        return 0; // negative (a colour outside sRGB) and NaN
    }

    if linear >= 1.0 {
        return 255;
    }

    let v = if linear <= 0.003_130_8 {
        12.92 * linear
    } else {
        1.055 * linear.powf(1.0 / 2.4) - 0.055
    };
    (v * 255.0).round() as u8
}

/// An 8-bit sRGB value as linear light (white 1.0): what Windows makes of an SDR pixel.
#[cfg(test)]
pub fn decode(value: u8) -> f64 {
    let v = f64::from(value) / 255.0;
    if v <= 0.040_45 {
        v / 12.92
    } else {
        ((v + 0.055) / 1.055).powf(2.4)
    }
}

/// An IEEE 754 half-precision float, by its bits.
pub fn half_to_f64(bits: u16) -> f64 {
    let sign = if bits & 0x8000 != 0 { -1.0 } else { 1.0 };
    let exponent = i32::from((bits >> 10) & 0x1f);
    let fraction = f64::from(bits & 0x3ff);
    let magnitude = match exponent {
        0 => fraction * 2f64.powi(-24), // zero and the denormals
        31 => {
            if fraction == 0.0 {
                f64::INFINITY
            } else {
                f64::NAN
            }
        }
        e => (1.0 + fraction / 1024.0) * 2f64.powi(e - 15),
    };
    sign * magnitude
}

#[cfg(test)]
mod tests {
    use super::*;

    /// The nearest half to `value` (searched: only the tests need it).
    fn to_half(value: f64) -> u16 {
        (0..=u16::MAX)
            .filter(|&bits| half_to_f64(bits).is_finite())
            .min_by(|&a, &b| {
                (half_to_f64(a) - value)
                    .abs()
                    .total_cmp(&(half_to_f64(b) - value).abs())
            })
            .unwrap()
    }

    fn pixel(r: f64, g: f64, b: f64) -> Vec<u8> {
        [r, g, b, 1.0]
            .iter()
            .flat_map(|&v| to_half(v).to_le_bytes())
            .collect()
    }

    #[test]
    fn halves_decode() {
        assert_eq!(half_to_f64(0x0000), 0.0);
        assert_eq!(half_to_f64(0x3c00), 1.0);
        assert_eq!(half_to_f64(0xc000), -2.0);
        assert_eq!(half_to_f64(0x3800), 0.5);
        assert_eq!(half_to_f64(0x0001), 2f64.powi(-24));
        assert_eq!(half_to_f64(0x7c00), f64::INFINITY);
        assert!(half_to_f64(0x7e00).is_nan());
    }

    #[test]
    fn sdr_white_comes_back_white_at_any_brightness() {
        for nits in [80.0, 200.0, 240.0, 480.0] {
            let scrgb = ScRgb::new(nits);
            let white = nits / REFERENCE_NITS;
            let mut rgb = [0u8; 3];
            scrgb.convert_row(&pixel(white, white, white), &mut rgb);
            assert_eq!(rgb, [255, 255, 255], "{nits} nits");
        }
    }

    #[test]
    fn every_sdr_value_round_trips() {
        for nits in [80.0, 200.0, 240.0] {
            let scrgb = ScRgb::new(nits);
            let white = nits / REFERENCE_NITS;
            for value in 0..=255u8 {
                let linear = decode(value) * white;
                let mut rgb = [0u8; 3];
                scrgb.convert_row(&pixel(linear, linear, linear), &mut rgb);
                assert!(
                    rgb[0].abs_diff(value) <= 1,
                    "{value} came back as {} at {nits} nits",
                    rgb[0]
                );
            }
        }
    }

    #[test]
    fn out_of_range_values_clamp() {
        let scrgb = ScRgb::new(200.0);
        let mut rgb = [1u8; 3];
        scrgb.convert_row(&pixel(10.0, -0.5, 0.0), &mut rgb);
        assert_eq!(rgb, [255, 0, 0]);
        assert_eq!(encode(f64::NAN), 0);
        assert_eq!(encode(f64::INFINITY), 255);
    }

    #[test]
    fn channels_keep_their_order() {
        let scrgb = ScRgb::new(80.0);
        let mut rgb = [0u8; 6];
        let mut row = pixel(1.0, 0.0, 0.0);
        row.extend(pixel(0.0, 0.0, 1.0));
        scrgb.convert_row(&row, &mut rgb);
        assert_eq!(rgb, [255, 0, 0, 0, 0, 255]);
    }

    #[test]
    fn measures_what_is_over_white() {
        let scrgb = ScRgb::new(160.0); // white is 2.0
        let mut row = pixel(2.0, 2.0, 2.0);
        row.extend(pixel(4.0, 1.0, 1.0));
        row.extend(pixel(0.5, 0.5, 0.5));
        let (over, brightest) = scrgb.measure_row(&row);
        assert_eq!(over, 1);
        assert!((brightest - 2.0).abs() < 0.01);
    }
}
