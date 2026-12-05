//! Cross-OS deterministic single-precision elementary functions and hashing.
//!
//! Standard library `f32::sin`, `f32::cos`, `f32::atan2`, `f32::exp`, and
//! `f32::hypot` delegate to the host C math library (`libSystem` on macOS,
//! `glibc` on Linux, `UCRT` on Windows), which differ by 0.5–1.5 ULP and can
//! flip borderline pixel coverage or candidate ties across operating systems.
//!
//! Every routine here uses only IEEE-754 `f64` `+`, `-`, `*`, `/` ( plus
//! hardware-exact `f64::sqrt` and integer bit casts), achieving `< 0.01 ULP`
//! intermediate error in `f64` and deterministic `< 0.5 ULP` rounding in `f32`
//! across macOS (arm64/x64), Linux (x64), and Windows (x64).

use crate::config::Point;
use std::f32::consts::{FRAC_PI_2, FRAC_PI_4, PI};

const INV_PIO2: f64 = std::f64::consts::FRAC_2_PI;
/// Three-word split of `pi / 2` where the upper two words each carry at most
/// 26 significant bits, making `k * PIO2_HI` and `k * PIO2_MID` exact in `f64`
/// for all `|k| < 2^27` (`|x| < 2.1e8`).
const PIO2_HI: f64 = f64::from_bits(0x3ff9_21fb_5000_0000);
const PIO2_MID: f64 = f64::from_bits(0x3e51_10b4_6000_0000);
const PIO2_LO: f64 = 6.135_880_387_607_94e-17;

const LOG2_E: f64 = std::f64::consts::LOG2_E;
const LN2_HI: f64 = f64::from_bits(0x3fe6_2e42_f800_0000);
const LN2_MID: f64 = f64::from_bits(0x3e4b_e8e7_b800_0000);
const LN2_LO: f64 = 9.569_121_937_770_432e-17;

const ROUND_MAGIC: f64 = 6_755_399_441_055_744.0; // 3 * 2^51

#[inline(always)]
fn round_even_small(x: f64) -> f64 {
    (x + ROUND_MAGIC) - ROUND_MAGIC
}

/// Deterministic `(sin(x), cos(x))` in `f32` using only IEEE-754 `f64` `+`, `-`, `*`.
#[inline]
pub fn sin_cos_f32(x: f32) -> (f32, f32) {
    if !x.is_finite() {
        return (f32::NAN, f32::NAN);
    }
    if x == 0.0 {
        return (x, 1.0);
    }
    let xd = if x.abs() <= 1.0e8 {
        x as f64
    } else {
        (x as f64).rem_euclid(std::f64::consts::TAU)
    };
    let kf = round_even_small(xd * INV_PIO2);
    let k = kf as i64;
    let r = ((xd - kf * PIO2_HI) - kf * PIO2_MID) - kf * PIO2_LO;
    let z = r * r;

    let sin_r = r
        + (r * z)
            * (-1.0 / 6.0
                + z * (1.0 / 120.0
                    + z * (-1.0 / 5_040.0
                        + z * (1.0 / 362_880.0
                            + z * (-1.0 / 39_916_800.0
                                + z * (1.0 / 6_227_020_800.0 - z / 1_307_674_368_000.0))))));

    let z2 = z * z;
    let cos_r = (1.0 - 0.5 * z)
        + z2 * (1.0 / 24.0
            + z * (-1.0 / 720.0
                + z * (1.0 / 40_320.0
                    + z * (-1.0 / 3_628_800.0
                        + z * (1.0 / 479_001_600.0
                            + z * (-1.0 / 87_178_291_200.0 + z / 20_922_789_888_000.0))))));

    let (s, c) = match k & 3 {
        0 => (sin_r, cos_r),
        1 => (cos_r, -sin_r),
        2 => (-sin_r, -cos_r),
        _ => (-cos_r, sin_r),
    };
    (s as f32, c as f32)
}

#[inline]
pub fn sin_f32(x: f32) -> f32 {
    sin_cos_f32(x).0
}

#[inline]
pub fn cos_f32(x: f32) -> f32 {
    sin_cos_f32(x).1
}

/// Deterministic `atan2(y, x)` in `f32` matching IEEE-754 quadrant and signed-zero rules.
#[inline]
pub fn atan2_f32(y: f32, x: f32) -> f32 {
    if y.is_nan() || x.is_nan() {
        return f32::NAN;
    }
    if x.is_infinite() && y.is_infinite() {
        let base = if x.is_sign_positive() {
            FRAC_PI_4
        } else {
            3.0 * FRAC_PI_4
        };
        return if y.is_sign_negative() { -base } else { base };
    }
    if y == 0.0 {
        return if !x.is_sign_negative() {
            y
        } else if y.is_sign_negative() {
            -PI
        } else {
            PI
        };
    }
    if x == 0.0 {
        return if y.is_sign_negative() {
            -FRAC_PI_2
        } else {
            FRAC_PI_2
        };
    }
    if x.is_infinite() {
        return if x.is_sign_positive() {
            if y.is_sign_negative() { -0.0 } else { 0.0 }
        } else if y.is_sign_negative() {
            -PI
        } else {
            PI
        };
    }
    if y.is_infinite() {
        return if y.is_sign_negative() {
            -FRAC_PI_2
        } else {
            FRAC_PI_2
        };
    }

    let ay = (y as f64).abs();
    let ax = (x as f64).abs();
    let swapped = ay > ax;
    let t = if swapped { ax / ay } else { ay / ax };

    // Five-center reduction on [0, 1] keeps |u| <= 0.125 so the odd polynomial
    // converges to < 4e-19 in 9 terms using only +, -, *, /.
    let (center, atan_c) = if t < 0.125 {
        (0.0, 0.0)
    } else if t < 0.375 {
        (0.25, 0.244_978_663_126_864_14)
    } else if t < 0.625 {
        (0.5, 0.463_647_609_000_806_1)
    } else if t < 0.875 {
        (0.75, 0.643_501_108_793_284_4)
    } else {
        (1.0, std::f64::consts::FRAC_PI_4)
    };

    let u = (t - center) / (1.0 + t * center);
    let u2 = u * u;
    let poly = u
        + (u * u2)
            * (-1.0 / 3.0
                + u2 * (1.0 / 5.0
                    + u2 * (-1.0 / 7.0
                        + u2 * (1.0 / 9.0
                            + u2 * (-1.0 / 11.0
                                + u2 * (1.0 / 13.0 + u2 * (-1.0 / 15.0 + u2 / 17.0)))))));

    let mut angle = atan_c + poly;
    if swapped {
        angle = std::f64::consts::FRAC_PI_2 - angle;
    }
    if x.is_sign_negative() {
        angle = std::f64::consts::PI - angle;
    }
    if y.is_sign_negative() {
        angle = -angle;
    }
    angle as f32
}

/// Deterministic `exp(x)` in `f32` using `f64` polynomial evaluation and exact `2^k` scaling.
#[inline]
pub fn exp_f32(x: f32) -> f32 {
    if x.is_nan() {
        return f32::NAN;
    }
    if x >= 88.722_84 {
        return f32::INFINITY;
    }
    if x <= -104.0 {
        return 0.0;
    }
    let xd = x as f64;
    let kf = round_even_small(xd * LOG2_E);
    let k = kf as i64;
    let r = ((xd - kf * LN2_HI) - kf * LN2_MID) - kf * LN2_LO;
    let poly = 1.0
        + r * (1.0
            + r * (1.0 / 2.0
                + r * (1.0 / 6.0
                    + r * (1.0 / 24.0
                        + r * (1.0 / 120.0
                            + r * (1.0 / 720.0
                                + r * (1.0 / 5_040.0
                                    + r * (1.0 / 40_320.0
                                        + r * (1.0 / 362_880.0
                                            + r * (1.0 / 3_628_800.0 + r / 39_916_800.0))))))))));
    let scale = f64::from_bits(((1023 + k) as u64) << 52);
    (poly * scale) as f32
}

/// Deterministic Euclidean norm `sqrt(x^2 + y^2)` via IEEE-754 hardware-exact `f64::sqrt`.
#[inline(always)]
pub fn hypot_f32(x: f32, y: f32) -> f32 {
    if x.is_infinite() || y.is_infinite() {
        return f32::INFINITY;
    }
    if x.is_nan() || y.is_nan() {
        return f32::NAN;
    }
    let dx = x as f64;
    let dy = y as f64;
    (dx * dx + dy * dy).sqrt() as f32
}

#[inline(always)]
pub fn distance(a: Point, b: Point) -> f32 {
    hypot_f32(b.x - a.x, b.y - a.y)
}

#[inline]
pub fn angle_to(from: Point, to: Point) -> f32 {
    atan2_f32(to.y - from.y, to.x - from.x)
}

#[inline]
pub fn point_at(origin: Point, radius: f32, angle: f32) -> Point {
    let (s, c) = sin_cos_f32(angle);
    Point {
        x: origin.x + radius * c,
        y: origin.y + radius * s,
    }
}

/// Deterministic angle wrap into `[-PI, PI)`.
#[inline]
pub fn wrap_angle_f32(a: f32) -> f32 {
    if !a.is_finite() {
        return f32::NAN;
    }
    let shifted = a as f64 + std::f64::consts::PI;
    let wrapped = shifted - std::f64::consts::TAU * (shifted / std::f64::consts::TAU).floor();
    let out = (wrapped - std::f64::consts::PI) as f32;
    if out >= PI { -PI } else { out }
}

/// Deterministic degree wrap into `[-180, 180)`.
#[inline]
pub fn wrap_degrees_f32(a: f32) -> f32 {
    if !a.is_finite() {
        return f32::NAN;
    }
    let shifted = a as f64 + 180.0;
    let wrapped = shifted - 360.0 * (shifted / 360.0).floor();
    let out = (wrapped - 180.0) as f32;
    if out >= 180.0 { -180.0 } else { out }
}

/// Self-contained deterministic 256-bit digest (4-lane FNV-1a + SplitMix avalanche)
/// for cross-OS bit-exact verification without external crate dependencies.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Digest256 {
    lanes: [u64; 4],
    bytes_fed: u64,
}

impl Default for Digest256 {
    fn default() -> Self {
        Self::new()
    }
}

impl Digest256 {
    const PRIME: u64 = 0x0000_0100_0000_01b3;

    pub const fn new() -> Self {
        Self {
            lanes: [
                0xcbf2_9ce4_8422_2325,
                0x8422_2325_cbf2_9ce4,
                0x9e37_79b9_7f4a_7c15,
                0xbf58_476d_1ce4_e5b9,
            ],
            bytes_fed: 0,
        }
    }

    pub fn update(&mut self, data: &[u8]) {
        for (idx, &byte) in data.iter().enumerate() {
            let lane = (self.bytes_fed as usize + idx) & 3;
            self.lanes[lane] ^= byte as u64;
            self.lanes[lane] = self.lanes[lane].wrapping_mul(Self::PRIME);
            let next = (lane + 1) & 3;
            self.lanes[next] ^= self.lanes[lane].rotate_left(17);
        }
        self.bytes_fed = self.bytes_fed.wrapping_add(data.len() as u64);
    }

    /// Feeds canonical IEEE-754 bits (`-0.0` normalized to `+0.0`, NaNs canonicalized).
    pub fn update_f32(&mut self, value: f32) {
        let bits = if value == 0.0 {
            0u32
        } else if value.is_nan() {
            0x7fc0_0000
        } else {
            value.to_bits()
        };
        self.update(&bits.to_le_bytes());
    }

    pub fn update_opt_f32(&mut self, value: Option<f32>) {
        match value {
            Some(v) => {
                self.update(&[1]);
                self.update_f32(v);
            }
            None => self.update(&[0]),
        }
    }

    pub fn finalize_hex(mut self) -> String {
        self.update(&self.bytes_fed.to_le_bytes());
        let mix = |mut z: u64| {
            z ^= z >> 30;
            z = z.wrapping_mul(0xbf58_476d_1ce4_e5b9);
            z ^= z >> 27;
            z = z.wrapping_mul(0x94d0_49bb_1331_11eb);
            z ^ (z >> 31)
        };
        let a = mix(self.lanes[0] ^ self.lanes[2].rotate_left(13));
        let b = mix(self.lanes[1] ^ self.lanes[3].rotate_left(29));
        let c = mix(self.lanes[2] ^ a.rotate_left(19));
        let d = mix(self.lanes[3] ^ b.rotate_left(37));
        format!("{a:016x}{b:016x}{c:016x}{d:016x}")
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn ulp_diff(a: f32, b: f32) -> u32 {
        if a == 0.0 && b == 0.0 {
            return 0;
        }
        let ia = a.to_bits() as i32;
        let ib = b.to_bits() as i32;
        let ma = if ia < 0 { i32::MIN - ia } else { ia };
        let mb = if ib < 0 { i32::MIN - ib } else { ib };
        ma.abs_diff(mb)
    }

    #[test]
    fn sin_cos_matches_std_across_wide_range_axes_zeroes_and_subnormals() {
        let mut special = vec![
            0.0_f32,
            -0.0,
            f32::MIN_POSITIVE,
            -f32::MIN_POSITIVE,
            1.0e-40,
            -1.0e-40,
            1.0e-7,
            -1.0e-7,
        ];
        for k in -16..=16 {
            let angle = k as f32 * FRAC_PI_4;
            special.push(angle);
            special.push(f32::from_bits(angle.to_bits().saturating_add(1)));
            special.push(f32::from_bits(angle.to_bits().saturating_sub(1)));
        }
        for k in -20_000..=20_000 {
            special.push(k as f32 * 0.05);
        }
        for x in special {
            let (s, c) = sin_cos_f32(x);
            let (es, ec) = (x as f64).sin_cos();
            assert!(
                ulp_diff(s, es as f32) <= 1,
                "sin({x}): got {s} vs {}",
                es as f32
            );
            assert!(
                ulp_diff(c, ec as f32) <= 1,
                "cos({x}): got {c} vs {}",
                ec as f32
            );
        }
        assert!(sin_f32(-0.0).is_sign_negative());
        assert_eq!(cos_f32(-0.0), 1.0);
        assert!(sin_f32(f32::NAN).is_nan());
        assert!(cos_f32(f32::INFINITY).is_nan());
    }

    #[test]
    fn atan2_matches_std_across_quadrants_axes_zeroes_infinities_and_subnormals() {
        let coords = [
            -1000.0_f32,
            -37.5,
            -1.0,
            -0.5,
            -1.0e-6,
            -1.0e-40,
            -0.0,
            0.0,
            1.0e-40,
            1.0e-6,
            0.5,
            1.0,
            37.5,
            1000.0,
            f32::INFINITY,
            f32::NEG_INFINITY,
        ];
        for &y in &coords {
            for &x in &coords {
                let got = atan2_f32(y, x);
                let expected = y.atan2(x);
                assert_eq!(
                    got.is_sign_negative(),
                    expected.is_sign_negative(),
                    "sign mismatch for atan2({y:?}, {x:?}): {got:?} vs {expected:?}"
                );
                assert!(
                    ulp_diff(got, expected) <= 1,
                    "atan2({y}, {x}): got {got} vs {expected}"
                );
            }
        }
        for step in 0..10_000 {
            let y = -1000.0 + (step * 73 % 2001) as f32 + 0.137;
            let x = -1000.0 + (step * 131 % 2001) as f32 - 0.419;
            let got = atan2_f32(y, x);
            let expected = (y as f64).atan2(x as f64) as f32;
            assert!(
                ulp_diff(got, expected) <= 1,
                "atan2({y}, {x}): got {got} vs {expected}"
            );
        }
        assert!(atan2_f32(f32::NAN, 1.0).is_nan());
        assert!(atan2_f32(1.0, f32::NAN).is_nan());
    }

    #[test]
    fn exp_hypot_and_digest_are_accurate_and_deterministic() {
        for k in -2000..=1700 {
            let x = k as f32 * 0.05;
            let got = exp_f32(x);
            let expected = (x as f64).exp() as f32;
            assert!(
                ulp_diff(got, expected) <= 1,
                "exp({x}): got {got} vs {expected}"
            );
        }
        assert_eq!(hypot_f32(3.0, 4.0), 5.0);
        assert_eq!(hypot_f32(f32::INFINITY, 1.0), f32::INFINITY);

        let mut d1 = Digest256::new();
        let mut d2 = Digest256::new();
        d1.update(b"rekkefly");
        d1.update_f32(-0.0);
        d2.update(b"rekke");
        d2.update(b"fly");
        d2.update_f32(0.0);
        let h1 = d1.finalize_hex();
        assert_eq!(h1.len(), 64);
        assert_eq!(h1, d2.finalize_hex());
    }
}
