//! Bounded clipboard-image conversion for the optional Codex adapter.
//!
//! Images are converted to PNG data URLs before they enter JSON-RPC. The
//! limits mirror the reference panel: at most four images per message, twelve
//! MiB per encoded image, and twenty-four MiB across one message.

use base64::{Engine as _, engine::general_purpose::STANDARD};

pub const MAX_ATTACHMENTS: usize = 4;
pub const MAX_IMAGE_DATA_URL_BYTES: usize = 12 * 1024 * 1024;
pub const MAX_TOTAL_DATA_URL_BYTES: usize = 24 * 1024 * 1024;
pub const MAX_PIXELS: usize = 16_000_000;

#[derive(Clone, Debug, Eq, PartialEq)]
pub struct ImageAttachment {
    pub data_url: String,
    pub width: usize,
    pub height: usize,
    pub thumbnail: ImageThumbnail,
}

impl ImageAttachment {
    pub fn encoded_bytes(&self) -> usize {
        self.data_url.len()
    }
}

#[derive(Clone, Debug, Eq, PartialEq)]
pub struct ImageThumbnail {
    pub width: u32,
    pub height: u32,
    pub rgba: Vec<u8>,
}

pub fn encode_rgba(width: usize, height: usize, rgba: &[u8]) -> Result<ImageAttachment, String> {
    if width == 0 || height == 0 {
        return Err("clipboard image has no pixels".to_string());
    }
    let pixels = width
        .checked_mul(height)
        .ok_or_else(|| "clipboard image dimensions overflow".to_string())?;
    if pixels > MAX_PIXELS {
        return Err("clipboard image is too large; copy a smaller image".to_string());
    }
    let expected_bytes = pixels
        .checked_mul(4)
        .ok_or_else(|| "clipboard image byte count overflow".to_string())?;
    if rgba.len() != expected_bytes {
        return Err("clipboard image data is incomplete".to_string());
    }

    let width_u32 = u32::try_from(width).map_err(|_| "clipboard image width is unsupported")?;
    let height_u32 = u32::try_from(height).map_err(|_| "clipboard image height is unsupported")?;
    let mut png_bytes = Vec::new();
    let mut encoder = png::Encoder::new(&mut png_bytes, width_u32, height_u32);
    encoder.set_color(png::ColorType::Rgba);
    encoder.set_depth(png::BitDepth::Eight);
    let mut writer = encoder
        .write_header()
        .map_err(|error| format!("could not encode clipboard image: {error}"))?;
    writer
        .write_image_data(rgba)
        .map_err(|error| format!("could not encode clipboard image: {error}"))?;
    drop(writer);

    let data_url = format!("data:image/png;base64,{}", STANDARD.encode(png_bytes));
    if data_url.len() > MAX_IMAGE_DATA_URL_BYTES {
        return Err("clipboard image is too large; copy a smaller image".to_string());
    }
    Ok(ImageAttachment {
        data_url,
        width,
        height,
        thumbnail: thumbnail(width, height, rgba),
    })
}

fn thumbnail(width: usize, height: usize, rgba: &[u8]) -> ImageThumbnail {
    const MAX_EDGE: usize = 64;
    let scale = width.max(height).div_ceil(MAX_EDGE).max(1);
    let thumbnail_width = width.div_ceil(scale).max(1);
    let thumbnail_height = height.div_ceil(scale).max(1);
    let mut pixels = Vec::with_capacity(thumbnail_width * thumbnail_height * 4);
    for y in 0..thumbnail_height {
        let source_y = (y * height / thumbnail_height).min(height - 1);
        for x in 0..thumbnail_width {
            let source_x = (x * width / thumbnail_width).min(width - 1);
            let source = (source_y * width + source_x) * 4;
            pixels.extend_from_slice(&rgba[source..source + 4]);
        }
    }
    ImageThumbnail {
        width: thumbnail_width as u32,
        height: thumbnail_height as u32,
        rgba: pixels,
    }
}

#[cfg(windows)]
pub fn clipboard_image() -> Result<ImageAttachment, String> {
    use std::ptr::null_mut;
    use windows_sys::Win32::System::{
        DataExchange::{GetClipboardData, OpenClipboard},
        Memory::{GlobalLock, GlobalSize, GlobalUnlock},
        Ole::{CF_DIB, CF_DIBV5},
    };

    if unsafe { OpenClipboard(null_mut()) } == 0 {
        return Err("could not open the clipboard".to_string());
    }
    let _guard = ClipboardGuard;
    let handle = [CF_DIBV5, CF_DIB]
        .into_iter()
        .map(|format| unsafe { GetClipboardData(u32::from(format)) })
        .find(|handle| !handle.is_null())
        .ok_or_else(|| "no image found on the clipboard".to_string())?;
    let size = unsafe { GlobalSize(handle) };
    let data = unsafe { GlobalLock(handle) } as *const u8;
    if data.is_null() || size == 0 {
        if !data.is_null() {
            unsafe { GlobalUnlock(handle) };
        }
        return Err("clipboard image data is unavailable".to_string());
    }
    let decoded = decode_dib(data, size);
    unsafe { GlobalUnlock(handle) };
    let (width, height, rgba) = decoded?;
    encode_rgba(width, height, &rgba)
}

#[cfg(windows)]
struct ClipboardGuard;

#[cfg(windows)]
impl Drop for ClipboardGuard {
    fn drop(&mut self) {
        use windows_sys::Win32::System::DataExchange::CloseClipboard;
        unsafe { CloseClipboard() };
    }
}

#[cfg(windows)]
fn decode_dib(data: *const u8, size: usize) -> Result<(usize, usize, Vec<u8>), String> {
    use std::{mem::size_of, slice};
    use windows_sys::Win32::Graphics::Gdi::{BI_BITFIELDS, BI_RGB, BITMAPINFOHEADER};

    if size < size_of::<BITMAPINFOHEADER>() {
        return Err("clipboard image header is incomplete".to_string());
    }
    // SAFETY: the size check above guarantees the fixed header is within the
    // locked global memory block; unaligned reads match the DIB wire layout.
    let header = unsafe { std::ptr::read_unaligned(data.cast::<BITMAPINFOHEADER>()) };
    if header.biSize < size_of::<BITMAPINFOHEADER>() as u32 || header.biPlanes != 1 {
        return Err("clipboard image header is unsupported".to_string());
    }
    let width = usize::try_from(header.biWidth)
        .ok()
        .filter(|value| *value > 0)
        .ok_or_else(|| "clipboard image width is unsupported".to_string())?;
    let height_value = header
        .biHeight
        .checked_abs()
        .ok_or_else(|| "clipboard image height is unsupported".to_string())?;
    let height = usize::try_from(height_value)
        .ok()
        .filter(|value| *value > 0)
        .ok_or_else(|| "clipboard image height is unsupported".to_string())?;
    let pixels = width
        .checked_mul(height)
        .ok_or_else(|| "clipboard image dimensions overflow".to_string())?;
    if pixels > MAX_PIXELS {
        return Err("clipboard image is too large; copy a smaller image".to_string());
    }
    let bytes_per_pixel = match header.biBitCount {
        24 => 3usize,
        32 => 4usize,
        _ => return Err("clipboard image must use 24-bit or 32-bit pixels".to_string()),
    };
    if header.biCompression != BI_RGB && header.biCompression != BI_BITFIELDS {
        return Err("clipboard image compression is unsupported".to_string());
    }
    let row_bytes = width
        .checked_mul(bytes_per_pixel)
        .ok_or_else(|| "clipboard image row is too wide".to_string())?;
    let row_stride = row_bytes
        .checked_add(3)
        .ok_or_else(|| "clipboard image row overflows".to_string())?
        / 4
        * 4;
    let mut offset =
        usize::try_from(header.biSize).map_err(|_| "clipboard image header is unsupported")?;
    if header.biCompression == BI_BITFIELDS && header.biSize == size_of::<BITMAPINFOHEADER>() as u32
    {
        offset = offset
            .checked_add(12)
            .ok_or_else(|| "clipboard image masks overflow".to_string())?;
    }
    let pixel_bytes = row_stride
        .checked_mul(height)
        .ok_or_else(|| "clipboard image byte count overflows".to_string())?;
    let end = offset
        .checked_add(pixel_bytes)
        .ok_or_else(|| "clipboard image data overflows".to_string())?;
    if end > size {
        return Err("clipboard image pixels are incomplete".to_string());
    }
    let output_len = pixels
        .checked_mul(4)
        .ok_or_else(|| "clipboard image output is too large".to_string())?;
    let mut rgba = Vec::with_capacity(output_len);
    let mut all_alpha_zero = header.biBitCount == 32;
    let top_down = header.biHeight < 0;
    for y in 0..height {
        let source_y = if top_down { y } else { height - 1 - y };
        let row_offset = offset + source_y * row_stride;
        // SAFETY: the checked end offset proves this row is inside the DIB.
        let row = unsafe { slice::from_raw_parts(data.add(row_offset), row_stride) };
        for x in 0..width {
            let index = x * bytes_per_pixel;
            rgba.push(row[index + 2]);
            rgba.push(row[index + 1]);
            rgba.push(row[index]);
            let alpha = if bytes_per_pixel == 4 {
                row[index + 3]
            } else {
                255
            };
            all_alpha_zero &= alpha == 0;
            rgba.push(alpha);
        }
    }
    if all_alpha_zero {
        for alpha in rgba[3..].iter_mut().step_by(4) {
            *alpha = 255;
        }
    }
    Ok((width, height, rgba))
}

#[cfg(not(windows))]
pub fn clipboard_image() -> Result<ImageAttachment, String> {
    Err("clipboard images are only supported on Windows".to_string())
}

#[cfg(test)]
mod tests {
    use super::{MAX_IMAGE_DATA_URL_BYTES, MAX_PIXELS, encode_rgba};

    #[test]
    fn encodes_small_rgba_image_as_png_data_url() {
        let image = encode_rgba(1, 1, &[255, 0, 0, 255]).expect("one pixel should encode");
        assert_eq!((image.width, image.height), (1, 1));
        assert_eq!((image.thumbnail.width, image.thumbnail.height), (1, 1));
        assert!(image.data_url.starts_with("data:image/png;base64,"));
        assert!(image.encoded_bytes() <= MAX_IMAGE_DATA_URL_BYTES);
    }

    #[test]
    fn rejects_incomplete_or_oversized_image_data() {
        assert!(encode_rgba(1, 1, &[0, 0, 0]).is_err());
        assert!(encode_rgba(MAX_PIXELS + 1, 1, &[]).is_err());
    }

    #[test]
    fn thumbnail_is_capped_without_changing_attachment_dimensions() {
        let rgba = vec![255; 128 * 64 * 4];
        let image = encode_rgba(128, 64, &rgba).expect("bounded test image should encode");
        assert_eq!((image.width, image.height), (128, 64));
        assert!(image.thumbnail.width <= 64);
        assert!(image.thumbnail.height <= 64);
        assert_eq!(
            image.thumbnail.rgba.len(),
            image.thumbnail.width as usize * image.thumbnail.height as usize * 4
        );
    }
}
