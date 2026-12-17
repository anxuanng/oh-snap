//! Turns HDR desktop frames into the 8-bit image every other part of oh-snap works with.
//!
//! On an HDR display Windows composes the desktop in scRGB: linear light, 16-bit floats,
//! 1.0 = 80 nits. Normal white sits higher, where the "SDR content brightness" slider puts
//! it. Asking DXGI for 8-bit frames clips everything above 80 nits, so the frame is taken as
//! floats and divided by that white level here.

use windows::Win32::Devices::Display::{
    DISPLAYCONFIG_DEVICE_INFO_GET_SDR_WHITE_LEVEL, DISPLAYCONFIG_DEVICE_INFO_GET_SOURCE_NAME, DISPLAYCONFIG_DEVICE_INFO_HEADER,
    DISPLAYCONFIG_MODE_INFO, DISPLAYCONFIG_PATH_INFO, DISPLAYCONFIG_SDR_WHITE_LEVEL, DISPLAYCONFIG_SOURCE_DEVICE_NAME,
    DisplayConfigGetDeviceInfo, GetDisplayConfigBufferSizes, QDC_ONLY_ACTIVE_PATHS, QueryDisplayConfig,
};
use windows::Win32::Foundation::ERROR_SUCCESS;
use windows::Win32::Graphics::Dxgi::Common::DXGI_COLOR_SPACE_RGB_FULL_G2084_NONE_P2020;
use windows::Win32::Graphics::Dxgi::{IDXGIOutput, IDXGIOutput6};
use windows::core::Interface;

pub const BYTES_PER_HDR_PIXEL: usize = 8;

/// The first half-float bit pattern that is not a finite positive number.
const HALF_INFINITY: u16 = 0x7C00;
const LARGEST_HALF: f32 = 65504.0;

pub fn is_hdr(output: &IDXGIOutput) -> bool {
    let Ok(output6) = output.cast::<IDXGIOutput6>() else {
        return false;
    };
    unsafe { output6.GetDesc1() }.is_ok_and(|desc| desc.ColorSpace == DXGI_COLOR_SPACE_RGB_FULL_G2084_NONE_P2020)
}

/// The scRGB value of normal white on the display with this GDI name (`\\.\DISPLAY1`).
/// `None` when Windows does not say.
pub fn sdr_white(device_name: &[u16; 32]) -> Option<f32> {
    let mut path_count = 0;
    let mut mode_count = 0;
    let sizes = unsafe { GetDisplayConfigBufferSizes(QDC_ONLY_ACTIVE_PATHS, &mut path_count, &mut mode_count) };
    if sizes != ERROR_SUCCESS {
        return None;
    }
    let mut paths = vec![DISPLAYCONFIG_PATH_INFO::default(); path_count as usize];
    let mut modes = vec![DISPLAYCONFIG_MODE_INFO::default(); mode_count as usize];
    let queried = unsafe {
        QueryDisplayConfig(QDC_ONLY_ACTIVE_PATHS, &mut path_count, paths.as_mut_ptr(), &mut mode_count, modes.as_mut_ptr(), None)
    };
    if queried != ERROR_SUCCESS {
        return None;
    }
    paths.truncate(path_count as usize);
    let path = paths.iter().find(|path| {
        let mut source = DISPLAYCONFIG_SOURCE_DEVICE_NAME {
            header: DISPLAYCONFIG_DEVICE_INFO_HEADER {
                r#type: DISPLAYCONFIG_DEVICE_INFO_GET_SOURCE_NAME,
                size: size_of::<DISPLAYCONFIG_SOURCE_DEVICE_NAME>() as u32,
                adapterId: path.sourceInfo.adapterId,
                id: path.sourceInfo.id,
            },
            ..Default::default()
        };
        let status = unsafe { DisplayConfigGetDeviceInfo(&mut source.header) };
        status == 0 && source.viewGdiDeviceName == *device_name
    })?;
    let mut level = DISPLAYCONFIG_SDR_WHITE_LEVEL {
        header: DISPLAYCONFIG_DEVICE_INFO_HEADER {
            r#type: DISPLAYCONFIG_DEVICE_INFO_GET_SDR_WHITE_LEVEL,
            size: size_of::<DISPLAYCONFIG_SDR_WHITE_LEVEL>() as u32,
            adapterId: path.targetInfo.adapterId,
            id: path.targetInfo.id,
        },
        ..Default::default()
    };
    let status = unsafe { DisplayConfigGetDeviceInfo(&mut level.header) };
    // The level is in thousandths of 80 nits.
    (status == 0 && level.SDRWhiteLevel > 0).then(|| level.SDRWhiteLevel as f32 / 1000.0)
}

/// Converts rows of RGBA half floats to tightly packed BGRA bytes. Colors up to normal white
/// come out exactly as an SDR display would show them. Brighter ones are dimmed to fit, all
/// channels together, so a highlight keeps its hue instead of turning yellow or white.
// Highlights lose their brightness steps above white; a tone curve would keep them
// but darken normal white in every ordinary snip.
pub fn to_bgra(source: &[u8], row_pitch: usize, width: usize, height: usize, white: f32) -> Vec<u8> {
    let mut converted = vec![0; width * height * 4];
    if converted.is_empty() {
        return converted;
    }
    let byte_of_half: Vec<u8> = (0..=u16::MAX)
        .map(|bits| if bits < HALF_INFINITY { encode(half_to_f32(bits) / white) } else { 0 })
        .collect();
    let brightest_plain = (0..HALF_INFINITY).rev().find(|bits| half_to_f32(*bits) <= white).unwrap_or(0) as i16;

    let threads = std::thread::available_parallelism().map_or(1, |count| count.get());
    let rows_per_thread = height.div_ceil(threads);
    std::thread::scope(|scope| {
        for (band_index, band) in converted.chunks_mut(rows_per_thread * width * 4).enumerate() {
            let byte_of_half = &byte_of_half;
            scope.spawn(move || {
                for (row_index, out_row) in band.chunks_exact_mut(width * 4).enumerate() {
                    let row_start = (band_index * rows_per_thread + row_index) * row_pitch;
                    let source_row = &source[row_start..row_start + width * BYTES_PER_HDR_PIXEL];
                    for (pixel, out) in source_row.chunks_exact(BYTES_PER_HDR_PIXEL).zip(out_row.chunks_exact_mut(4)) {
                        let [red, green, blue] = [0, 2, 4].map(|at| u16::from_le_bytes([pixel[at], pixel[at + 1]]));
                        // Half floats sort like signed integers, and negative ones stay below zero.
                        let brightest = (red as i16).max(green as i16).max(blue as i16);
                        let [red, green, blue] = if brightest <= brightest_plain {
                            [red, green, blue].map(|bits| byte_of_half[bits as usize])
                        } else {
                            let dim = white / half_to_f32(brightest as u16);
                            [red, green, blue].map(|bits| byte_of_half[f32_to_half(half_to_f32(bits) * dim) as usize])
                        };
                        out.copy_from_slice(&[blue, green, red, 255]);
                    }
                }
            });
        }
    });
    converted
}

/// Negative values are colors outside sRGB and count as zero. Infinity and NaN, which the
/// desktop should never hold, count as the largest number.
fn half_to_f32(bits: u16) -> f32 {
    if bits & 0x8000 != 0 {
        return 0.0;
    }
    if bits >= HALF_INFINITY {
        return LARGEST_HALF;
    }
    // The same bits one float size up, with the difference in exponent bias put back.
    f32::from_bits((bits as u32) << 13) * 2f32.powi(112)
}

/// The nearest half float to a number from zero to `LARGEST_HALF`.
fn f32_to_half(value: f32) -> u16 {
    (((value * 2f32.powi(-112)).to_bits() + 0x1000) >> 13) as u16
}

/// Linear light to an sRGB byte.
fn encode(linear: f32) -> u8 {
    let linear = linear.clamp(0.0, 1.0);
    let encoded = if linear <= 0.0031308 { linear * 12.92 } else { 1.055 * linear.powf(1.0 / 2.4) - 0.055 };
    (encoded * 255.0).round() as u8
}

#[cfg(test)]
mod tests {
    use super::*;

    fn half(value: f32) -> u16 {
        (0..HALF_INFINITY)
            .min_by(|a, b| (half_to_f32(*a) - value).abs().total_cmp(&(half_to_f32(*b) - value).abs()))
            .unwrap()
    }

    fn pixel(red: u16, green: u16, blue: u16) -> Vec<u8> {
        [red, green, blue, half(1.0)].iter().flat_map(|bits| bits.to_le_bytes()).collect()
    }

    #[test]
    fn half_floats_decode() {
        assert_eq!(half_to_f32(0x3C00), 1.0);
        assert_eq!(half_to_f32(0x4000), 2.0);
        assert_eq!(half_to_f32(0x7BFF), LARGEST_HALF);
        assert_eq!(half_to_f32(0xBC00), 0.0);
    }

    #[test]
    fn every_sdr_color_survives_at_any_white_level() {
        for white in [1.0, 2.85, 6.0] {
            for byte in 0..=255u8 {
                let encoded = byte as f32 / 255.0;
                let linear = if encoded <= 0.04045 { encoded / 12.92 } else { ((encoded + 0.055) / 1.055).powf(2.4) };
                let gray = half(linear * white);
                assert_eq!(to_bgra(&pixel(gray, gray, gray), 8, 1, 1, white), [byte, byte, byte, 255], "white {white}");
            }
        }
    }

    #[test]
    fn half_floats_survive_a_round_trip() {
        for bits in 0..HALF_INFINITY {
            assert_eq!(f32_to_half(half_to_f32(bits)), bits);
        }
    }

    #[test]
    fn dimmed_highlights_match_the_exact_curve() {
        for white in [1.0, 2.85, 6.0] {
            for bits in (0..half(20.0)).step_by(7) {
                let exact = encode(half_to_f32(bits) / 20.0);
                let shown = to_bgra(&pixel(half(20.0), bits, 0), 8, 1, 1, white);
                assert!(shown[2] == 255 && shown[1].abs_diff(exact) <= 1, "white {white} bits {bits}: {shown:?}, exact {exact}");
            }
        }
    }

    #[test]
    fn a_highlight_keeps_its_hue() {
        let orange = to_bgra(&pixel(half(1.0), half(0.5), 0), 8, 1, 1, 1.0);
        let bright_orange = to_bgra(&pixel(half(8.0), half(4.0), 0), 8, 1, 1, 1.0);
        assert_eq!(bright_orange, orange);
    }

    #[test]
    fn odd_numbers_and_row_padding_are_handled() {
        let mut rows = pixel(0xBC00, 0, 0);
        rows.extend([0xAA; 8]);
        rows.extend(pixel(HALF_INFINITY, 0x7E00, 0));
        assert_eq!(to_bgra(&rows, 16, 1, 2, 1.0), [0, 0, 0, 255, 0, 255, 255, 255]);
    }
}
