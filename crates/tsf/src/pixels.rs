//! Small pixel helpers shared by the taskbar icon and the mode badge.

/// Color of the private-mode dot (muted crimson-rose).
pub(crate) const PRIVATE_RED: (f32, f32, f32) = (201.0, 93.0, 99.0);

/// Draws the private-mode dot over a 32-bit BGRA bitmap.
///
/// `premultiplied` selects the format: the mode badge stores premultiplied
/// pixels for `UpdateLayeredWindow`, while icons keep straight alpha.
pub(crate) fn paint_private_dot(
    px: &mut [u32],
    width: i32,
    height: i32,
    center: (f32, f32),
    radius: f32,
    premultiplied: bool,
) {
    let (cx, cy) = center;
    for y in 0..height {
        for x in 0..width {
            let d = (((x as f32 + 0.5) - cx).powi(2) + ((y as f32 + 0.5) - cy).powi(2)).sqrt();
            let src_a = (radius - d + 0.5).clamp(0.0, 1.0);
            if src_a <= 0.0 {
                continue;
            }
            let i = (y * width + x) as usize;
            let dst = px[i];
            let dst_a = ((dst >> 24) & 0xFF) as f32 / 255.0;
            let (mut dr, mut dg, mut db) = (
                ((dst >> 16) & 0xFF) as f32,
                ((dst >> 8) & 0xFF) as f32,
                (dst & 0xFF) as f32,
            );
            if !premultiplied {
                // Straight alpha: scale the destination color by its alpha
                // before blending, then divide out the result's alpha.
                dr *= dst_a;
                dg *= dst_a;
                db *= dst_a;
            }
            let keep = 1.0 - src_a;
            let a = src_a + dst_a * keep;
            if a <= 0.0 {
                continue;
            }
            let r = PRIVATE_RED.0 * src_a + dr * keep;
            let g = PRIVATE_RED.1 * src_a + dg * keep;
            let b = PRIVATE_RED.2 * src_a + db * keep;
            let (r, g, b) = if premultiplied {
                (r, g, b)
            } else {
                // Compute a single reciprocal from a clamped divisor instead of
                // dividing three channels separately: SLP vectorization packs
                // 3-channel divisions into a 4-lane `divps` whose unused 4th
                // lane can execute `0.0 / 0.0` and raise
                // STATUS_FLOAT_INVALID_OPERATION in hosts that unmask SSE FP
                // exceptions.
                let inv_a = 1.0 / a.max(f32::EPSILON);
                (r * inv_a, g * inv_a, b * inv_a)
            };
            let byte = |v: f32| v.round().clamp(0.0, 255.0) as u32;
            px[i] = (byte(a * 255.0) << 24) | (byte(r) << 16) | (byte(g) << 8) | byte(b);
        }
    }
}

#[cfg(test)]
pub(crate) mod tests {
    use super::paint_private_dot;

    /// Runs `f` with SSE invalid-operation, divide-by-zero, and overflow
    /// exceptions unmasked on x86/x86_64, mirroring hosts such as AFXW.EXE.
    #[cfg(any(target_arch = "x86", target_arch = "x86_64"))]
    pub(crate) fn with_unmasked_fp_exceptions<R>(f: impl FnOnce() -> R) -> R {
        struct Guard(u32);
        impl Drop for Guard {
            fn drop(&mut self) {
                unsafe {
                    std::arch::asm!(
                        "ldmxcsr [{}]",
                        in(reg) &self.0,
                        options(nostack, preserves_flags),
                    );
                }
            }
        }
        let mut saved = 0u32;
        unsafe {
            std::arch::asm!(
                "stmxcsr [{}]",
                in(reg) &mut saved,
                options(nostack, preserves_flags),
            );
        }
        let _guard = Guard(saved);
        // Clear sticky status flags (bits 0..=5) and unmask IM (7), ZM (9), OM (10).
        let unmasked = (saved & !0x3F) & !(0x0080 | 0x0200 | 0x0400);
        unsafe {
            std::arch::asm!(
                "ldmxcsr [{}]",
                in(reg) &unmasked,
                options(nostack, preserves_flags),
            );
        }
        f()
    }

    #[cfg(not(any(target_arch = "x86", target_arch = "x86_64")))]
    pub(crate) fn with_unmasked_fp_exceptions<R>(f: impl FnOnce() -> R) -> R {
        f()
    }

    #[test]
    fn paints_an_opaque_dot_and_leaves_the_rest_alone() {
        let mut px = vec![0u32; 16 * 16];
        with_unmasked_fp_exceptions(|| {
            paint_private_dot(&mut px, 16, 16, (13.0, 13.0), 3.0, false);
        });
        assert_eq!(px[13 * 16 + 13] >> 24, 0xFF);
        assert_eq!(px[0], 0);
        let dot = px[13 * 16 + 13];
        assert!(dot >> 16 & 0xFF > dot >> 8 & 0xFF, "the dot is red");
        assert_eq!(px[15 * 16 + 15] >> 24, 0, "outside the radius stays clear");
    }

    #[test]
    fn blends_over_premultiplied_pixels() {
        let mut px = vec![0u32; 8 * 8];
        px[7 * 8 + 7] = 0x80_80_80_80;
        with_unmasked_fp_exceptions(|| {
            paint_private_dot(&mut px, 8, 8, (6.5, 6.5), 2.0, true);
        });
        assert!(
            px[7 * 8 + 7] >> 24 > 0x80,
            "the dot is composited over the pixel"
        );
    }
}
