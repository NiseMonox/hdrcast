//! The system clipboard: invites go out through it and are noticed on it, and while a viewer controls the host, what
//! is copied on one computer is put on the other's (`clipboard_sync.rs`): text, or a picture carried as PNG.

use hdrcast_control::clipboard::{Clip, MAX_CLIP_BYTES};

/// The largest picture carried, in bytes of RGBA (a 5K screen is 59 MB): beyond it, encoding and the transfer take
/// longer than anyone waits to paste.
const MAX_PIXEL_BYTES: usize = 160 << 20;

/// The clipboard's text, or "" when it holds none or another program has it open (often a chat client).
pub fn read_text() -> String {
    arboard::Clipboard::new().and_then(|mut c| c.get_text()).unwrap_or_default()
}

pub fn write_text(text: &str) -> Result<(), String> {
    arboard::Clipboard::new().and_then(|mut c| c.set_text(text.to_string())).map_err(|e| e.to_string())
}

/// The system's clipboard change counter, so the text is only read when something new was copied.
/// `None` where watching the clipboard for invites is not done (macOS tells the user about every read).
pub fn sequence_number() -> Option<u64> {
    if cfg!(windows) {
        change_count()
    } else {
        None
    }
}

/// The clipboard's change counter: it moves whenever anything is copied (by `write_clip` too), and looking at it
/// reads nothing (macOS asks the user before an app reads what another one copied, not about this).
pub fn change_count() -> Option<u64> {
    #[cfg(windows)]
    {
        // SAFETY: takes no arguments and only reads a counter.
        Some(u64::from(unsafe { windows::Win32::System::DataExchange::GetClipboardSequenceNumber() }))
    }
    #[cfg(target_os = "macos")]
    {
        Some(mac::change_count())
    }
    #[cfg(not(any(windows, target_os = "macos")))]
    {
        None
    }
}

/// What the clipboard holds, as it is carried: its text if it has some, else its picture. `None` for anything else
/// (files, nothing at all); an error for what cannot be read or is too large to carry.
pub fn read_clip() -> Result<Option<Clip>, String> {
    let mut board = arboard::Clipboard::new().map_err(|e| e.to_string())?;
    // on a Mac each read may be asked about: only what is there is read, and a PNG as it is
    #[cfg(target_os = "macos")]
    let (text, png, image) = mac::kinds();
    #[cfg(not(target_os = "macos"))]
    let (text, png, image) = (true, false, true);
    if text {
        match board.get_text() {
            Ok(text) if text.len() > MAX_CLIP_BYTES => return Err(too_large(text.len())),
            Ok(text) if !text.is_empty() => return Ok(Some(Clip::Text(text))),
            Ok(_) | Err(arboard::Error::ContentNotAvailable) => {}
            Err(e) => return Err(e.to_string()),
        }
    }
    #[cfg(target_os = "macos")]
    if png {
        if let Some(png) = mac::png() {
            return if png.len() > MAX_CLIP_BYTES { Err(too_large(png.len())) } else { Ok(Some(Clip::Png(png))) };
        }
    }
    #[cfg(not(target_os = "macos"))]
    let _ = png;
    if image {
        match board.get_image() {
            Ok(image) => {
                if image.width.saturating_mul(image.height).saturating_mul(4) > MAX_PIXEL_BYTES {
                    return Err(format!("a picture of {}x{} is too large to carry", image.width, image.height));
                }
                let png = encode_png(image.width, image.height, &image.bytes)?;
                return if png.len() > MAX_CLIP_BYTES { Err(too_large(png.len())) } else { Ok(Some(Clip::Png(png))) };
            }
            Err(arboard::Error::ContentNotAvailable) => {}
            Err(e) => return Err(e.to_string()),
        }
    }
    Ok(None)
}

fn too_large(bytes: usize) -> String {
    format!("{:.1} MB is more than the {} MB carried", bytes as f64 / 1e6, MAX_CLIP_BYTES >> 20)
}

/// Puts `clip` on the clipboard (a picture as the system's own kind of picture, which every program pastes).
pub fn write_clip(clip: &Clip) -> Result<(), String> {
    let mut board = arboard::Clipboard::new().map_err(|e| e.to_string())?;
    match clip {
        Clip::Text(text) => board.set_text(text.clone()).map_err(|e| e.to_string()),
        Clip::Png(png) => {
            let (width, height, rgba) = decode_png(png)?;
            board.set_image(arboard::ImageData { width, height, bytes: rgba.into() }).map_err(|e| e.to_string())
        }
    }
}

fn encode_png(width: usize, height: usize, rgba: &[u8]) -> Result<Vec<u8>, String> {
    if width == 0 || height == 0 || rgba.len() != width * height * 4 {
        return Err("the clipboard's picture is malformed".to_string());
    }
    let mut out = Vec::new();
    let mut encoder = png::Encoder::new(&mut out, width as u32, height as u32);
    encoder.set_color(png::ColorType::Rgba);
    encoder.set_depth(png::BitDepth::Eight);
    encoder.set_compression(png::Compression::Fast);
    let mut writer = encoder.write_header().map_err(|e| e.to_string())?;
    writer.write_image_data(rgba).map_err(|e| e.to_string())?;
    writer.finish().map_err(|e| e.to_string())?;
    Ok(out)
}

/// A PNG as width, height and RGBA bytes (8 bits each, whatever the file had).
fn decode_png(png: &[u8]) -> Result<(usize, usize, Vec<u8>), String> {
    let mut decoder = png::Decoder::new_with_limits(std::io::Cursor::new(png), png::Limits { bytes: MAX_PIXEL_BYTES });
    decoder.set_transformations(png::Transformations::normalize_to_color8());
    let mut reader = decoder.read_info().map_err(|e| format!("the picture cannot be read: {e}"))?;
    let size = reader.output_buffer_size().filter(|&n| n <= MAX_PIXEL_BYTES).ok_or("the picture is too large")?;
    let mut buffer = vec![0; size];
    let info = reader.next_frame(&mut buffer).map_err(|e| format!("the picture cannot be read: {e}"))?;
    buffer.truncate(info.buffer_size());
    let rgba = match info.color_type {
        png::ColorType::Rgba => buffer,
        png::ColorType::Rgb => buffer.chunks_exact(3).flat_map(|p| [p[0], p[1], p[2], 255]).collect(),
        png::ColorType::GrayscaleAlpha => buffer.chunks_exact(2).flat_map(|p| [p[0], p[0], p[0], p[1]]).collect(),
        png::ColorType::Grayscale => buffer.iter().flat_map(|&g| [g, g, g, 255]).collect(),
        png::ColorType::Indexed => return Err("the picture's colours cannot be read".to_string()),
    };
    Ok((info.width as usize, info.height as usize, rgba))
}

#[cfg(target_os = "macos")]
mod mac {
    use objc2_app_kit::{NSPasteboard, NSPasteboardTypePNG, NSPasteboardTypeString, NSPasteboardTypeTIFF};

    pub fn change_count() -> u64 {
        NSPasteboard::generalPasteboard().changeCount() as u64
    }

    /// Whether the pasteboard holds text, a PNG and a TIFF picture, from its list of types (nothing is read).
    pub fn kinds() -> (bool, bool, bool) {
        let Some(types) = NSPasteboard::generalPasteboard().types() else { return (false, false, false) };
        // SAFETY: AppKit's constant type names, valid for the life of the process.
        let (text, png, tiff) = unsafe { (NSPasteboardTypeString, NSPasteboardTypePNG, NSPasteboardTypeTIFF) };
        (types.containsObject(text), types.containsObject(png), types.containsObject(tiff))
    }

    /// The pasteboard's PNG as it is (screenshots and browsers put one there).
    pub fn png() -> Option<Vec<u8>> {
        // SAFETY: as in `kinds`.
        let png = unsafe { NSPasteboardTypePNG };
        NSPasteboard::generalPasteboard().dataForType(png).map(|data| data.to_vec())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_picture_survives_the_png_it_is_carried_as() {
        let (w, h) = (3, 2);
        let rgba: Vec<u8> = (0..w * h * 4).map(|i| (i * 37 % 256) as u8).collect();
        let png = encode_png(w, h, &rgba).unwrap();
        assert_eq!(&png[..8], b"\x89PNG\r\n\x1a\n");
        assert_eq!(decode_png(&png).unwrap(), (w, h, rgba));
        assert!(encode_png(w, h, &[0; 5]).is_err(), "a buffer that is not w x h x 4");
        assert!(decode_png(b"not a picture").is_err());
    }

    #[test]
    fn a_png_made_elsewhere_becomes_rgba() {
        // a grey picture with 16 bits per sample, as some programs copy them
        let mut grey = Vec::new();
        {
            let mut encoder = png::Encoder::new(&mut grey, 2, 1);
            encoder.set_color(png::ColorType::Grayscale);
            encoder.set_depth(png::BitDepth::Sixteen);
            encoder.write_header().unwrap().write_image_data(&[0x80, 0x00, 0xff, 0xff]).unwrap();
        }
        assert_eq!(decode_png(&grey).unwrap(), (2, 1, vec![0x80, 0x80, 0x80, 255, 255, 255, 255, 255]));
        // and one without alpha
        let mut rgb = Vec::new();
        {
            let mut encoder = png::Encoder::new(&mut rgb, 1, 1);
            encoder.set_color(png::ColorType::Rgb);
            encoder.set_depth(png::BitDepth::Eight);
            encoder.write_header().unwrap().write_image_data(&[1, 2, 3]).unwrap();
        }
        assert_eq!(decode_png(&rgb).unwrap(), (1, 1, vec![1, 2, 3, 255]));
    }
}
