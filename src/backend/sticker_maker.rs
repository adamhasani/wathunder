//! Turns a picture, GIF, or short video into a WhatsApp sticker: 512x512
//! WebP, still (under WhatsApp's 100 KB limit) or animated (under its
//! 500 KB limit), with the chosen emojis, pack name, and author in its
//! metadata.
//!
//! The pack name, author, and shape are the person's own choices, kept in
//! `sticker-maker.json` in the config folder. The sticker dialog
//! (`ui::dialogs::sticker_maker`) writes that file; this module reads it
//! when a sticker is made, so the choice travels without a new command
//! field. A missing or unreadable file means the defaults: pack
//! "WAThunder", no author, the crop filling the square.

use std::io::{Read, Write};
use std::process::{Command, Stdio};

use serde::{Deserialize, Serialize};

use crate::model::StickerCrop;

/// WhatsApp's sticker side, in pixels.
pub const SIDE: u32 = 512;
/// WhatsApp rejects still stickers larger than this.
const LIMIT: usize = 100 * 1024;
/// WhatsApp rejects animated stickers larger than this.
const ANIM_LIMIT: usize = 500 * 1024;
/// The longest animation kept; a longer source is cut here.
const MAX_ANIM_MS: u32 = 6_000;
/// The most frames kept, whatever the source's rate.
const MAX_FRAMES: usize = 90;
/// Frames are scaled to at most this side before shaping, so a 4K video
/// does not sit in memory at full size ninety times over.
const MAX_FRAME_SIDE: u32 = 1024;

/// How the picture sits in the square.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
enum Shape {
    /// The crop fills the whole square.
    #[default]
    Full,
    /// The whole picture fits inside, padded around the short side.
    Fit,
    /// The crop, cut to a circle.
    Circle,
    /// The crop, with rounded corners.
    Rounded,
}

/// The person's sticker choices, as the dialog saves them.
#[derive(Clone, Debug, Serialize, Deserialize)]
#[serde(default)]
struct MakerPrefs {
    pack_name: String,
    author: String,
    shape: Shape,
}

impl Default for MakerPrefs {
    fn default() -> Self {
        Self {
            pack_name: "WAThunder".to_owned(),
            author: String::new(),
            shape: Shape::Full,
        }
    }
}

impl MakerPrefs {
    /// The saved choices, or the defaults when there are none to read.
    fn load() -> Self {
        let path = crate::paths::AppDirs::discover()
            .config
            .join("sticker-maker.json");
        std::fs::read(path)
            .ok()
            .and_then(|bytes| serde_json::from_slice(&bytes).ok())
            .unwrap_or_default()
    }

    /// The metadata a sticker made under these choices carries. An empty
    /// pack name falls back to the default rather than shipping nameless,
    /// and the pack id follows the name and author, so two people's packs
    /// do not claim to be one pack on the phone.
    fn info(&self, emojis: &[String]) -> crate::sticker_meta::StickerInfo {
        let pack = self.pack_name.trim();
        let pack = if pack.is_empty() { "WAThunder" } else { pack };
        let author = self.author.trim();
        let pack_id = if pack == "WAThunder" && author.is_empty() {
            // The id stickers made before the choice existed carry.
            "zapfast".to_owned()
        } else {
            let mut id = format!("wathunder.{}", slug(pack));
            if !author.is_empty() {
                id.push('.');
                id.push_str(&slug(author));
            }
            id.truncate(64);
            id
        };
        crate::sticker_meta::StickerInfo {
            pack_id,
            pack_name: pack.to_owned(),
            publisher: author.to_owned(),
            emojis: emojis.to_vec(),
        }
    }
}

/// A pack or author name as an id piece: lowercase letters and digits,
/// everything else a dash, never empty.
fn slug(name: &str) -> String {
    let mut slug = String::new();
    for ch in name.chars() {
        if ch.is_ascii_alphanumeric() {
            slug.push(ch.to_ascii_lowercase());
        } else if !slug.is_empty() && !slug.ends_with('-') {
            slug.push('-');
        }
    }
    let slug = slug.trim_end_matches('-');
    if slug.is_empty() {
        "pack".to_owned()
    } else {
        slug.to_owned()
    }
}

/// A picture's or video's size and whether it has any transparent pixel.
pub fn inspect(bytes: &[u8]) -> Result<(u32, u32, bool), String> {
    if is_video(bytes) {
        let (width, height) = video_size(bytes)?;
        return Ok((width, height, false));
    }
    let picture = image::load_from_memory(bytes)
        .map_err(|error| format!("This picture could not be read: {error}"))?;
    let transparent =
        picture.color().has_alpha() && picture.to_rgba8().pixels().any(|pixel| pixel[3] < 255);
    Ok((picture.width(), picture.height(), transparent))
}

/// Makes the sticker under the saved pack, author, and shape choices.
/// Without `transparent`, see-through areas become white (a circle's or
/// rounded corners' outside stays see-through either way).
pub fn make(
    bytes: &[u8],
    crop: StickerCrop,
    transparent: bool,
    emojis: &[String],
) -> Result<Vec<u8>, String> {
    make_with(bytes, crop, transparent, emojis, &MakerPrefs::load())
}

fn make_with(
    bytes: &[u8],
    crop: StickerCrop,
    transparent: bool,
    emojis: &[String],
    prefs: &MakerPrefs,
) -> Result<Vec<u8>, String> {
    let webp = if let Some((frames, crop)) = animated_frames(bytes, crop)? {
        let frames: Vec<(image::RgbaImage, u32)> = frames
            .into_iter()
            .map(|(frame, delay)| (shape_frame(&frame, crop, transparent, prefs.shape), delay))
            .collect();
        encode_animated(&frames)?
    } else {
        let picture = image::load_from_memory(bytes)
            .map_err(|error| format!("This picture could not be read: {error}"))?
            .to_rgba8();
        encode(&shape_frame(&picture, crop, transparent, prefs.shape))?
    };
    let info = prefs.info(emojis);
    Ok(crate::sticker_meta::write(&webp, &info).unwrap_or(webp))
}

/// One frame as the sticker's square: cropped or fitted to 512, whitened
/// when transparency is not kept, and cut to the shape.
fn shape_frame(
    frame: &image::RgbaImage,
    crop: StickerCrop,
    transparent: bool,
    shape: Shape,
) -> image::RgbaImage {
    let mut sticker = match shape {
        Shape::Fit => {
            let scale = (f64::from(SIDE) / f64::from(frame.width().max(1)))
                .min(f64::from(SIDE) / f64::from(frame.height().max(1)));
            let width = ((f64::from(frame.width()) * scale).round() as u32).clamp(1, SIDE);
            let height = ((f64::from(frame.height()) * scale).round() as u32).clamp(1, SIDE);
            let fitted = image::imageops::resize(
                frame,
                width,
                height,
                image::imageops::FilterType::Lanczos3,
            );
            let pad = if transparent {
                image::Rgba([0, 0, 0, 0])
            } else {
                image::Rgba([255, 255, 255, 255])
            };
            let mut canvas = image::RgbaImage::from_pixel(SIDE, SIDE, pad);
            image::imageops::overlay(
                &mut canvas,
                &fitted,
                i64::from((SIDE - width) / 2),
                i64::from((SIDE - height) / 2),
            );
            canvas
        }
        _ => {
            let crop = crop.clamped(frame.width(), frame.height());
            let square =
                image::imageops::crop_imm(frame, crop.x, crop.y, crop.side, crop.side).to_image();
            image::imageops::resize(&square, SIDE, SIDE, image::imageops::FilterType::Lanczos3)
        }
    };
    if !transparent {
        for pixel in sticker.pixels_mut() {
            let alpha = f32::from(pixel[3]) / 255.0;
            for channel in 0..3 {
                pixel[channel] =
                    (f32::from(pixel[channel]) * alpha + 255.0 * (1.0 - alpha)).round() as u8;
            }
            pixel[3] = 255;
        }
    }
    // The mask goes on last, so a circle's outside is see-through even
    // when the inside was whitened.
    match shape {
        Shape::Circle => mask(&mut sticker, |x, y| {
            let (dx, dy) = (x - 255.5, y - 255.5);
            256.0 - (dx * dx + dy * dy).sqrt()
        }),
        Shape::Rounded => mask(&mut sticker, |x, y| {
            // Signed distance to a rounded square of radius 96.
            let (dx, dy) = (
                (x - 255.5).abs() - (256.0 - 96.0),
                (y - 255.5).abs() - (256.0 - 96.0),
            );
            let outside = (dx.max(0.0).powi(2) + dy.max(0.0).powi(2)).sqrt();
            96.0 - outside - dx.max(dy).min(0.0)
        }),
        Shape::Full | Shape::Fit => {}
    }
    sticker
}

/// Multiplies alpha by how far inside the shape each pixel sits, with a
/// one-pixel feather so the edge is not jagged. `inside` returns the
/// signed distance from the edge, positive within.
fn mask(sticker: &mut image::RgbaImage, inside: impl Fn(f32, f32) -> f32) {
    for (x, y, pixel) in sticker.enumerate_pixels_mut() {
        let cover = (inside(x as f32 + 0.5, y as f32 + 0.5) + 0.5).clamp(0.0, 1.0);
        pixel[3] = (f32::from(pixel[3]) * cover).round() as u8;
    }
}

/// A lossy still WebP, lowering quality until it fits WhatsApp's limit.
fn encode(sticker: &image::RgbaImage) -> Result<Vec<u8>, String> {
    let mut smallest = Vec::new();
    for quality in [85.0, 70.0, 55.0, 40.0, 25.0] {
        let webp = encode_at(sticker, quality)?;
        if webp.len() <= LIMIT {
            return Ok(webp);
        }
        smallest = webp;
    }
    Ok(smallest)
}

/// One pass of libwebp's simple lossy encoder, which keeps the alpha channel.
fn encode_at(sticker: &image::RgbaImage, quality: f32) -> Result<Vec<u8>, String> {
    let (width, height) = sticker.dimensions();
    let mut output: *mut u8 = std::ptr::null_mut();
    // SAFETY: the buffer holds width * height RGBA pixels with a stride of
    // width * 4, and libwebp allocates `output`, which is copied out and
    // released with WebPFree before returning.
    let bytes = unsafe {
        let size = libwebp_sys::WebPEncodeRGBA(
            sticker.as_raw().as_ptr(),
            width as i32,
            height as i32,
            (width * 4) as i32,
            quality,
            &mut output,
        );
        if output.is_null() {
            return Err("Could not encode the sticker".to_owned());
        }
        let bytes = std::slice::from_raw_parts(output, size).to_vec();
        libwebp_sys::WebPFree(output.cast());
        bytes
    };
    if bytes.is_empty() {
        return Err("Could not encode the sticker".to_owned());
    }
    Ok(bytes)
}

/// An animated WebP under WhatsApp's 500 KB limit, trading quality and
/// then frame rate until it fits. The metadata chunk still has to fit
/// after this, so the target leaves it room.
fn encode_animated(frames: &[(image::RgbaImage, u32)]) -> Result<Vec<u8>, String> {
    // (quality, keep every nth frame), best first. A long animation
    // skips the attempts that cannot fit, since each one encodes every
    // frame again.
    let attempts: &[(f32, usize)] = if frames.len() > 75 {
        &[
            (80.0, 2),
            (60.0, 2),
            (40.0, 2),
            (60.0, 4),
            (25.0, 2),
            (15.0, 4),
        ]
    } else if frames.len() > 45 {
        &[
            (60.0, 1),
            (80.0, 2),
            (40.0, 1),
            (60.0, 2),
            (25.0, 1),
            (40.0, 2),
            (25.0, 2),
            (15.0, 4),
        ]
    } else {
        &[
            (80.0, 1),
            (60.0, 1),
            (80.0, 2),
            (40.0, 1),
            (60.0, 2),
            (25.0, 1),
            (40.0, 2),
            (60.0, 4),
            (25.0, 2),
            (15.0, 4),
        ]
    };
    for &(quality, step) in attempts {
        let webp = encode_animated_at(&thinned(frames, step), quality)?;
        if webp.len() + 2048 <= ANIM_LIMIT {
            return Ok(webp);
        }
    }
    Err("This animation is too large for a WhatsApp sticker, even shortened".to_owned())
}

/// Every `step`th frame, the skipped frames' time added to the kept one
/// before them, so the animation keeps its pace.
fn thinned(frames: &[(image::RgbaImage, u32)], step: usize) -> Vec<(&image::RgbaImage, u32)> {
    if step <= 1 {
        return frames
            .iter()
            .map(|(frame, delay)| (frame, *delay))
            .collect();
    }
    let mut kept: Vec<(&image::RgbaImage, u32)> = Vec::new();
    for (index, (frame, delay)) in frames.iter().enumerate() {
        if index % step == 0 {
            kept.push((frame, *delay));
        } else if let Some((_, kept_delay)) = kept.last_mut() {
            *kept_delay += delay;
        }
    }
    kept
}

fn encode_animated_at(
    frames: &[(&image::RgbaImage, u32)],
    quality: f32,
) -> Result<Vec<u8>, String> {
    let options = webp_animation::EncoderOptions {
        encoding_config: Some(webp_animation::EncodingConfig {
            encoding_type: webp_animation::EncodingType::new_lossy(),
            quality,
            // Faster than the default 4; the ladder above may run this
            // several times over ninety frames.
            method: 2,
        }),
        ..Default::default()
    };
    let mut encoder = webp_animation::Encoder::new_with_options((SIDE, SIDE), options)
        .map_err(|_| "Could not encode the sticker".to_owned())?;
    let mut at = 0i32;
    for (frame, delay) in frames {
        encoder
            .add_frame(frame.as_raw(), at)
            .map_err(|_| "Could not encode the sticker".to_owned())?;
        at += (*delay).max(20) as i32;
    }
    let webp = encoder
        .finalize(at)
        .map_err(|_| "Could not encode the sticker".to_owned())?;
    Ok(webp.to_vec())
}

/// The frames of an animated source (GIF, animated WebP, video) with
/// their delays in milliseconds, cut to the length and count a sticker
/// may have, and the crop scaled to the frames as decoded. `None` for a
/// still picture, which the caller reads itself.
fn animated_frames(
    bytes: &[u8],
    crop: StickerCrop,
) -> Result<Option<(Vec<(image::RgbaImage, u32)>, StickerCrop)>, String> {
    let decoded = if bytes.starts_with(b"GIF8") {
        Some(gif_frames(bytes, crop)?)
    } else if crate::animation::webp_moves(bytes) {
        Some(webp_frames(bytes, crop)?)
    } else if is_video(bytes) {
        Some(video_frames(bytes, crop)?)
    } else {
        None
    };
    let Some((frames, crop)) = decoded else {
        return Ok(None);
    };
    // One frame is a still picture wearing an animated container.
    if frames.len() < 2 {
        return Ok(None);
    }
    Ok(Some((capped(frames), crop)))
}

/// Cuts an animation to the sticker's length and frame count, merging
/// delays when frames have to go so it keeps its pace.
fn capped(frames: Vec<(image::RgbaImage, u32)>) -> Vec<(image::RgbaImage, u32)> {
    let mut kept = Vec::new();
    let mut total = 0u32;
    for (frame, delay) in frames {
        if total >= MAX_ANIM_MS {
            break;
        }
        let delay = delay.clamp(20, 1000).min(MAX_ANIM_MS - total);
        total += delay;
        kept.push((frame, delay));
    }
    while kept.len() > MAX_FRAMES {
        let pairs: Vec<(image::RgbaImage, u32)> = thinned(&kept, 2)
            .into_iter()
            .map(|(frame, delay)| (frame.clone(), delay))
            .collect();
        kept = pairs;
    }
    kept
}

/// Scales frames down to [`MAX_FRAME_SIDE`] and the crop with them.
fn scaled_down(
    frames: Vec<(image::RgbaImage, u32)>,
    crop: StickerCrop,
) -> (Vec<(image::RgbaImage, u32)>, StickerCrop) {
    let Some((first, _)) = frames.first() else {
        return (frames, crop);
    };
    let side = first.width().max(first.height());
    if side <= MAX_FRAME_SIDE {
        return (frames, crop);
    }
    let factor = f64::from(MAX_FRAME_SIDE) / f64::from(side);
    let scale = |value: u32| ((f64::from(value) * factor).round() as u32).max(1);
    let frames = frames
        .into_iter()
        .map(|(frame, delay)| {
            let resized = image::imageops::resize(
                &frame,
                scale(frame.width()),
                scale(frame.height()),
                image::imageops::FilterType::Triangle,
            );
            (resized, delay)
        })
        .collect();
    (
        frames,
        StickerCrop {
            x: scale(crop.x),
            y: scale(crop.y),
            side: scale(crop.side),
        },
    )
}

fn gif_frames(
    bytes: &[u8],
    crop: StickerCrop,
) -> Result<(Vec<(image::RgbaImage, u32)>, StickerCrop), String> {
    use image::{AnimationDecoder, ImageDecoder};
    let mut decoder = image::codecs::gif::GifDecoder::new(std::io::Cursor::new(bytes))
        .map_err(|error| format!("This picture could not be read: {error}"))?;
    // The GIF decoder starts without limits and composites onto the canvas
    // the file declares; bound it as the animation player does.
    let mut limits = image::Limits::default();
    limits.max_image_width = Some(4096);
    limits.max_image_height = Some(4096);
    limits.max_alloc = Some(64 * 1024 * 1024);
    decoder
        .set_limits(limits)
        .map_err(|error| format!("This picture could not be read: {error}"))?;
    let mut frames = Vec::new();
    let mut total = 0u32;
    for frame in decoder.into_frames() {
        if total >= MAX_ANIM_MS || frames.len() >= 600 {
            break;
        }
        let frame = frame.map_err(|error| format!("This picture could not be read: {error}"))?;
        let (numerator, denominator) = frame.delay().numer_denom_ms();
        let delay = (numerator / denominator.max(1)).max(20);
        total += delay;
        frames.push((frame.into_buffer(), delay));
    }
    if frames.is_empty() {
        return Err("This picture could not be read".to_owned());
    }
    Ok(scaled_down(frames, crop))
}

fn webp_frames(
    bytes: &[u8],
    crop: StickerCrop,
) -> Result<(Vec<(image::RgbaImage, u32)>, StickerCrop), String> {
    let decoder = webp_animation::Decoder::new(bytes)
        .map_err(|_| "This picture could not be read".to_owned())?;
    let (width, height) = decoder.dimensions();
    if width > 4096 || height > 4096 {
        return Err("This picture could not be read".to_owned());
    }
    let mut frames = Vec::new();
    let mut previous = 0i32;
    for frame in decoder.into_iter() {
        if previous >= MAX_ANIM_MS as i32 || frames.len() >= 600 {
            break;
        }
        let image = image::RgbaImage::from_raw(width, height, frame.data().to_vec())
            .ok_or_else(|| "This picture could not be read".to_owned())?;
        // A frame's delay is the gap to the next; the last one borrows
        // the gap before it, as the player shows it.
        let delay = (frame.timestamp() - previous).max(20) as u32;
        previous = frame.timestamp();
        frames.push((image, delay));
    }
    // Timestamps name when a frame starts, so each delay belongs to the
    // frame before the one it was measured on.
    let mut delays: Vec<u32> = frames.iter().skip(1).map(|(_, delay)| *delay).collect();
    delays.push(*delays.last().unwrap_or(&100));
    let frames: Vec<(image::RgbaImage, u32)> = frames
        .into_iter()
        .map(|(frame, _)| frame)
        .zip(delays)
        .collect();
    if frames.is_empty() {
        return Err("This picture could not be read".to_owned());
    }
    Ok(scaled_down(frames, crop))
}

/// Whether the bytes are a video container this module can open: MP4/MOV,
/// WebM/Matroska, or AVI, by their magic rather than a name.
fn is_video(bytes: &[u8]) -> bool {
    (bytes.len() > 8 && &bytes[4..8] == b"ftyp")
        || bytes.starts_with(&[0x1a, 0x45, 0xdf, 0xa3])
        || (bytes.len() > 12 && &bytes[0..4] == b"RIFF" && &bytes[8..12] == b"AVI ")
}

/// The demuxer `ffmpeg` must read these bytes with, pinned rather than
/// probed so a crafted file cannot send it to the network.
fn ffmpeg_format(bytes: &[u8]) -> Option<&'static str> {
    if bytes.len() > 8 && &bytes[4..8] == b"ftyp" {
        Some("mov")
    } else if bytes.starts_with(&[0x1a, 0x45, 0xdf, 0xa3]) {
        Some("matroska")
    } else if bytes.len() > 12 && &bytes[8..12] == b"AVI " {
        Some("avi")
    } else {
        None
    }
}

fn video_size(bytes: &[u8]) -> Result<(u32, u32), String> {
    if let Some(size) = mp4_size(bytes) {
        return Ok(size);
    }
    let file = temp_video(bytes)?;
    probe_size(file.path(), ffmpeg_format(bytes))
        .ok_or_else(|| "This video could not be read".to_owned())
}

fn mp4_size(bytes: &[u8]) -> Option<(u32, u32)> {
    let mp4 = mp4::Mp4Reader::read_header(std::io::Cursor::new(bytes), bytes.len() as u64).ok()?;
    let track = mp4
        .tracks()
        .values()
        .find(|track| track.track_type().ok() == Some(mp4::TrackType::Video))?;
    let (width, height) = (u32::from(track.width()), u32::from(track.height()));
    (width > 0 && height > 0).then_some((width, height))
}

/// The video's frames: H.264 MP4 decoded here, anything else through
/// `ffmpeg` when the computer has it.
fn video_frames(
    bytes: &[u8],
    crop: StickerCrop,
) -> Result<(Vec<(image::RgbaImage, u32)>, StickerCrop), String> {
    if let Some(frames) = mp4_frames(bytes) {
        return Ok(scaled_down(frames, crop));
    }
    ffmpeg_frames(bytes, crop).ok_or_else(|| {
        "This video could not be read. MP4 video works as it is; other kinds need ffmpeg installed"
            .to_owned()
    })
}

/// Decodes an H.264 MP4's first seconds in-process, keeping about fifteen
/// frames a second. `None` when it is not one this can decode.
fn mp4_frames(bytes: &[u8]) -> Option<Vec<(image::RgbaImage, u32)>> {
    let mut mp4 =
        mp4::Mp4Reader::read_header(std::io::Cursor::new(bytes), bytes.len() as u64).ok()?;
    let (track_id, timescale, sps, pps, count, rate) = {
        let track = mp4
            .tracks()
            .values()
            .find(|track| track.track_type().ok() == Some(mp4::TrackType::Video))?;
        (
            track.track_id(),
            u64::from(track.timescale().max(1)),
            track.sequence_parameter_set().ok()?.to_vec(),
            track.picture_parameter_set().ok()?.to_vec(),
            track.sample_count(),
            track.frame_rate(),
        )
    };
    // Flushing after every packet breaks streams with B-frames; the
    // decoder gives frames back in display order on its own.
    let mut decoder = openh264::decoder::Decoder::with_api_config(
        openh264::OpenH264API::from_source(),
        openh264::decoder::DecoderConfig::new()
            .flush_after_decode(openh264::decoder::Flush::NoFlush),
    )
    .ok()?;
    let mut parameters = Vec::new();
    crate::animation::push_annex_b(&mut parameters, &sps);
    crate::animation::push_annex_b(&mut parameters, &pps);
    let _ = decoder.decode(&parameters);
    // Keep every nth decoded frame: decoded order is display order, so
    // the kept ones are evenly spaced at about fifteen a second.
    let step = ((rate / 15.0).round() as usize).max(1);
    let delay = ((1000.0 * step as f64 / rate.max(1.0)).round() as u32).clamp(20, 1000);
    let mut frames = Vec::new();
    let mut decoded = 0usize;
    let mut keep = |yuv: &openh264::decoder::DecodedYUV<'_>, frames: &mut Vec<_>| {
        if decoded % step == 0 && frames.len() < MAX_FRAMES {
            if let Some(frame) = yuv_frame(yuv) {
                frames.push((frame, delay));
            }
        }
        decoded += 1;
    };
    for sample_id in 1..=count {
        if frames.len() >= MAX_FRAMES {
            break;
        }
        let sample = mp4.read_sample(track_id, sample_id).ok()??;
        let at_ms = (sample.start_time as i128 + i128::from(sample.rendering_offset)) * 1000
            / timescale as i128;
        if at_ms > i128::from(MAX_ANIM_MS) + 500 {
            break;
        }
        let mut annex_b = Vec::with_capacity(sample.bytes.len() + 16);
        crate::animation::avcc_to_annex_b(&mut annex_b, &sample.bytes);
        if let Ok(Some(yuv)) = decoder.decode(&annex_b) {
            keep(&yuv, &mut frames);
        }
    }
    if frames.len() < MAX_FRAMES
        && let Ok(rest) = decoder.flush_remaining()
    {
        for yuv in &rest {
            keep(yuv, &mut frames);
        }
    }
    (frames.len() >= 2).then_some(frames)
}

fn yuv_frame(yuv: &openh264::decoder::DecodedYUV<'_>) -> Option<image::RgbaImage> {
    use openh264::formats::YUVSource;
    let (width, height) = yuv.dimensions();
    if width == 0 || height == 0 || width > 8192 || height > 8192 {
        return None;
    }
    let mut rgba = vec![0u8; width * height * 4];
    yuv.write_rgba8(&mut rgba);
    let frame = image::RgbaImage::from_raw(width as u32, height as u32, rgba)?;
    // Shrink now, not after ninety full-size frames are held.
    let side = frame.width().max(frame.height());
    if side <= MAX_FRAME_SIDE {
        return Some(frame);
    }
    let factor = f64::from(MAX_FRAME_SIDE) / f64::from(side);
    Some(image::imageops::resize(
        &frame,
        ((f64::from(frame.width()) * factor).round() as u32).max(1),
        ((f64::from(frame.height()) * factor).round() as u32).max(1),
        image::imageops::FilterType::Triangle,
    ))
}

/// Writes video bytes to a temporary file for `ffmpeg`, which reads a
/// path, not a pipe it could seek in.
fn temp_video(bytes: &[u8]) -> Result<tempfile::NamedTempFile, String> {
    let mut file =
        tempfile::NamedTempFile::new().map_err(|_| "This video could not be read".to_owned())?;
    file.write_all(bytes)
        .map_err(|_| "This video could not be read".to_owned())?;
    file.flush()
        .map_err(|_| "This video could not be read".to_owned())?;
    Ok(file)
}

/// Starts `ffmpeg` or `ffprobe` without a console window on Windows.
fn media_tool(program: &str) -> Command {
    #[cfg_attr(not(windows), allow(unused_mut))]
    let mut command = Command::new(program);
    #[cfg(windows)]
    {
        use std::os::windows::process::CommandExt;
        command.creation_flags(windows_sys::Win32::System::Threading::CREATE_NO_WINDOW);
    }
    command
}

/// The size a video shows at, from ffprobe, swapped for a quarter turn.
fn probe_size(path: &std::path::Path, format: Option<&str>) -> Option<(u32, u32)> {
    let output = media_tool("ffprobe")
        .args([
            "-v",
            "error",
            "-protocol_whitelist",
            "file",
            "-f",
            format?,
            "-select_streams",
            "v:0",
            "-show_entries",
            "stream=width,height:stream_side_data=rotation:stream_tags=rotate",
            "-of",
            "default=noprint_wrappers=1",
        ])
        .arg(path)
        .output()
        .ok()?;
    let probe = String::from_utf8_lossy(&output.stdout);
    let (mut width, mut height, mut rotation) = (None, None, None);
    for line in probe.lines() {
        let Some((key, value)) = line.trim().split_once('=') else {
            continue;
        };
        match key {
            "width" => width = value.trim().parse::<u32>().ok(),
            "height" => height = value.trim().parse::<u32>().ok(),
            "rotation" | "TAG:rotate" => rotation = value.trim().parse::<f64>().ok(),
            _ => {}
        }
    }
    let (width, height) = (width.filter(|&w| w > 0)?, height.filter(|&h| h > 0)?);
    let quarter = (rotation.unwrap_or(0.0) / 90.0).round();
    if quarter.is_finite() && quarter % 2.0 != 0.0 {
        Some((height, width))
    } else {
        Some((width, height))
    }
}

/// Decodes a video's first seconds through `ffmpeg` at fifteen frames a
/// second, scaled to the frame cap, the crop scaled with it. `ffmpeg`
/// turns rotated video upright, so the crop is read in displayed pixels,
/// as the dialog showed them.
fn ffmpeg_frames(
    bytes: &[u8],
    crop: StickerCrop,
) -> Option<(Vec<(image::RgbaImage, u32)>, StickerCrop)> {
    let format = ffmpeg_format(bytes)?;
    let file = temp_video(bytes).ok()?;
    let (width, height) = probe_size(file.path(), Some(format))?;
    let factor = (f64::from(MAX_FRAME_SIDE) / f64::from(width.max(height))).min(1.0);
    let out_width = ((f64::from(width) * factor).round() as u32).max(2) & !1;
    let out_height = ((f64::from(height) * factor).round() as u32).max(2) & !1;
    let mut child = media_tool("ffmpeg")
        .args([
            "-v",
            "error",
            "-protocol_whitelist",
            "file",
            "-f",
            format,
            "-i",
        ])
        .arg(file.path())
        .args([
            "-an",
            "-t",
            &(MAX_ANIM_MS / 1000).to_string(),
            "-vf",
            &format!("fps=15,scale={out_width}:{out_height}"),
            "-frames:v",
            &MAX_FRAMES.to_string(),
            "-f",
            "rawvideo",
            "-pix_fmt",
            "rgba",
            "pipe:1",
        ])
        .stdout(Stdio::piped())
        .stderr(Stdio::null())
        .stdin(Stdio::null())
        .spawn()
        .ok()?;
    let mut stdout = child.stdout.take()?;
    let frame_bytes = (out_width * out_height * 4) as usize;
    let mut frames = Vec::new();
    let mut buffer = vec![0u8; frame_bytes];
    while frames.len() < MAX_FRAMES && stdout.read_exact(&mut buffer).is_ok() {
        let frame = image::RgbaImage::from_raw(out_width, out_height, buffer.clone())?;
        frames.push((frame, 1000 / 15));
    }
    let _ = child.kill();
    let _ = child.wait();
    if frames.len() < 2 {
        return None;
    }
    let scale = f64::from(out_width) / f64::from(width);
    let scaled = |value: u32| ((f64::from(value) * scale).round() as u32).max(1);
    Some((
        frames,
        StickerCrop {
            x: scaled(crop.x),
            y: scaled(crop.y),
            side: scaled(crop.side),
        },
    ))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn png(width: u32, height: u32, see_through: bool) -> Vec<u8> {
        use image::ImageEncoder;
        let picture = image::RgbaImage::from_fn(width, height, |x, _| {
            let alpha = if see_through && x < width / 2 { 0 } else { 255 };
            image::Rgba([200, (x % 256) as u8, 40, alpha])
        });
        let mut bytes = Vec::new();
        image::codecs::png::PngEncoder::new(&mut bytes)
            .write_image(&picture, width, height, image::ExtendedColorType::Rgba8)
            .expect("encodes");
        bytes
    }

    fn prefs(shape: Shape) -> MakerPrefs {
        MakerPrefs {
            shape,
            ..Default::default()
        }
    }

    #[test]
    fn a_picture_becomes_a_still_512_pixel_sticker_with_its_emojis() {
        let source = png(800, 600, true);
        assert_eq!(inspect(&source).expect("reads"), (800, 600, true));
        let crop = StickerCrop::centered(800, 600);
        assert_eq!((crop.x, crop.y, crop.side), (100, 0, 600));
        let sticker = make_with(
            &source,
            crop,
            true,
            &["🎨".to_owned()],
            &MakerPrefs::default(),
        )
        .expect("makes");
        assert!(sticker.len() <= LIMIT);
        let decoder =
            image::codecs::webp::WebPDecoder::new(std::io::Cursor::new(&sticker)).expect("webp");
        assert!(!decoder.has_animation(), "a still sticker");
        let picture = image::load_from_memory(&sticker)
            .expect("decodes")
            .to_rgba8();
        assert_eq!(picture.dimensions(), (SIDE, SIDE));
        assert!(
            picture.get_pixel(5, 256)[3] < 16,
            "the see-through half stays"
        );
        assert_eq!(crate::sticker_meta::emojis(&sticker), vec!["🎨"]);
    }

    #[test]
    fn without_transparency_the_background_turns_white() {
        let source = png(64, 64, true);
        let sticker = make_with(
            &source,
            StickerCrop::centered(64, 64),
            false,
            &[],
            &MakerPrefs::default(),
        )
        .expect("makes");
        let picture = image::load_from_memory(&sticker)
            .expect("decodes")
            .to_rgba8();
        let corner = picture.get_pixel(5, 256);
        assert_eq!(corner[3], 255);
        assert!(corner[0] > 240 && corner[1] > 240 && corner[2] > 240);
        assert!(!inspect(&png(8, 8, false)).expect("reads").2);
    }

    #[test]
    fn the_pack_and_author_come_from_the_choices() {
        let source = png(64, 64, false);
        let choices = MakerPrefs {
            pack_name: "Kucing Lucu!".to_owned(),
            author: "Adam H.".to_owned(),
            shape: Shape::Full,
        };
        let sticker =
            make_with(&source, StickerCrop::centered(64, 64), true, &[], &choices).expect("makes");
        let info = crate::sticker_meta::read(&sticker).expect("metadata");
        assert_eq!(info.pack_name, "Kucing Lucu!");
        assert_eq!(info.publisher, "Adam H.");
        assert_eq!(info.pack_id, "wathunder.kucing-lucu.adam-h");
        // The defaults keep the id older stickers carry.
        let plain = make_with(
            &source,
            StickerCrop::centered(64, 64),
            true,
            &[],
            &MakerPrefs::default(),
        )
        .expect("makes");
        let info = crate::sticker_meta::read(&plain).expect("metadata");
        assert_eq!(info.pack_name, "WAThunder");
        assert_eq!(info.pack_id, "zapfast");
        assert_eq!(slug("!!!"), "pack");
    }

    #[test]
    fn circle_and_rounded_cut_the_corners_and_fit_pads() {
        let source = png(200, 100, false);
        for shape in [Shape::Circle, Shape::Rounded] {
            let sticker = make_with(
                &source,
                StickerCrop::centered(200, 100),
                false,
                &[],
                &prefs(shape),
            )
            .expect("makes");
            let picture = image::load_from_memory(&sticker)
                .expect("decodes")
                .to_rgba8();
            assert!(picture.get_pixel(2, 2)[3] < 16, "{shape:?} corner is cut");
            assert_eq!(
                picture.get_pixel(256, 256)[3],
                255,
                "{shape:?} middle stays"
            );
        }
        // Fit keeps the whole 2:1 picture: see-through bands top and
        // bottom, the picture across the middle.
        let sticker = make_with(
            &source,
            StickerCrop::centered(200, 100),
            true,
            &[],
            &prefs(Shape::Fit),
        )
        .expect("makes");
        let picture = image::load_from_memory(&sticker)
            .expect("decodes")
            .to_rgba8();
        assert!(picture.get_pixel(256, 10)[3] < 16, "the pad is see-through");
        assert_eq!(picture.get_pixel(256, 256)[3], 255);
        assert_eq!(picture.get_pixel(5, 256)[3], 255, "the full width shows");
    }

    fn gif(frames: usize, delay_ms: u32) -> Vec<u8> {
        let mut bytes = Vec::new();
        {
            let mut encoder = image::codecs::gif::GifEncoder::new(&mut bytes);
            encoder
                .set_repeat(image::codecs::gif::Repeat::Infinite)
                .expect("repeat");
            for index in 0..frames {
                let shade = (index * 37 % 256) as u8;
                let frame = image::Frame::from_parts(
                    image::RgbaImage::from_fn(120, 90, |x, y| {
                        let lit = (x as usize + index * 8) % 120 < 30 && y > 20 && y < 70;
                        if lit {
                            image::Rgba([255, shade, 40, 255])
                        } else {
                            image::Rgba([20, 30, 90, 255])
                        }
                    }),
                    0,
                    0,
                    image::Delay::from_numer_denom_ms(delay_ms, 1),
                );
                encoder.encode_frame(frame).expect("frame");
            }
        }
        bytes
    }

    #[test]
    fn a_gif_stays_moving_as_an_animated_sticker() {
        let source = gif(12, 100);
        assert_eq!(inspect(&source).expect("reads").0, 120);
        let sticker = make_with(
            &source,
            StickerCrop::centered(120, 90),
            true,
            &["🎞️".to_owned()],
            &MakerPrefs::default(),
        )
        .expect("makes");
        assert!(sticker.len() <= ANIM_LIMIT, "{} bytes", sticker.len());
        assert!(crate::animation::webp_moves(&sticker), "it moves");
        let decoder = webp_animation::Decoder::new(&sticker).expect("webp");
        assert_eq!(decoder.dimensions(), (SIDE, SIDE));
        let frames: Vec<_> = decoder.into_iter().collect();
        assert!(frames.len() >= 10, "{} frames kept", frames.len());
        assert_eq!(crate::sticker_meta::emojis(&sticker), vec!["🎞️"]);
    }

    #[test]
    fn a_long_animation_is_cut_to_the_sticker_length() {
        // 200 frames at 100 ms is twenty seconds; six may stay.
        let source = gif(200, 100);
        let sticker = make_with(
            &source,
            StickerCrop::centered(120, 90),
            true,
            &[],
            &MakerPrefs::default(),
        )
        .expect("makes");
        assert!(sticker.len() <= ANIM_LIMIT);
        let decoder = webp_animation::Decoder::new(&sticker).expect("webp");
        let last = decoder.into_iter().last().expect("frames").timestamp();
        assert!(last <= MAX_ANIM_MS as i32, "ends at {last} ms");
    }

    /// A real video file, named by the person running the test:
    /// `ZAPFAST_TEST_VIDEO=clip.mp4 cargo test video_becomes`.
    #[test]
    #[ignore = "needs a video file named in ZAPFAST_TEST_VIDEO"]
    fn a_video_becomes_an_animated_sticker() {
        let path = std::env::var("ZAPFAST_TEST_VIDEO").expect("a video path");
        let bytes = std::fs::read(path).expect("reads");
        let (width, height, _) = inspect(&bytes).expect("inspects");
        let sticker = make_with(
            &bytes,
            StickerCrop::centered(width, height),
            false,
            &[],
            &MakerPrefs::default(),
        )
        .expect("makes");
        assert!(sticker.len() <= ANIM_LIMIT, "{} bytes", sticker.len());
        assert!(crate::animation::webp_moves(&sticker));
        let decoder = webp_animation::Decoder::new(&sticker).expect("webp");
        assert_eq!(decoder.dimensions(), (SIDE, SIDE));
        assert!(decoder.into_iter().count() >= 10);
    }
}
