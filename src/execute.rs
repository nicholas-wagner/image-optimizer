//! Runs jpegoptim, pngcrush, and cwebp. Originals are never overwritten.
//!
//! jpegoptim does not copy a file into `--dest` when it cannot shrink it.
//! The output is staged in a temp directory and copied into place, and the
//! untouched input is copied when jpegoptim skips the file.

use crate::analyze::{self, ImageInfo};
use crate::commands::{self, display_command};
use crate::model::{self, Decision, Encode, Recommendation, SourceFormat, WebpMode};
use crate::settings::{self, Settings};
use crate::tools::ToolPaths;
use image::codecs::jpeg::JpegEncoder;
use image::{DynamicImage, ExtendedColorType, ImageDecoder, ImageEncoder};
use std::collections::HashSet;
use std::fs;
use std::io::BufWriter;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{SystemTime, UNIX_EPOCH};

static WORK_SEQ: AtomicU64 = AtomicU64::new(0);

#[derive(Clone)]
pub struct CancelFlag {
    flag: Arc<AtomicBool>,
    pids: Arc<Mutex<Vec<u32>>>,
}

impl CancelFlag {
    pub fn new() -> Self {
        Self {
            flag: Arc::new(AtomicBool::new(false)),
            pids: Arc::new(Mutex::new(Vec::new())),
        }
    }

    pub fn cancel(&self) {
        self.flag.store(true, Ordering::Relaxed);
        let pids = self
            .pids
            .lock()
            .map(|guard| guard.clone())
            .unwrap_or_default();
        for pid in pids {
            kill_pid(pid);
        }
    }

    pub fn is_cancelled(&self) -> bool {
        self.flag.load(Ordering::Relaxed)
    }
}

impl Default for CancelFlag {
    fn default() -> Self {
        Self::new()
    }
}

#[derive(Clone, Debug)]
pub struct OptimizeOutcome {
    pub output_path: PathBuf,
    pub output_bytes: u64,
    pub commands: Vec<String>,
    pub note: String,
}

struct Scratch {
    path: PathBuf,
}

impl Scratch {
    fn new(label: &str) -> Result<Self, String> {
        let nanos = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .map(|d| d.as_nanos())
            .unwrap_or(0);
        let n = WORK_SEQ.fetch_add(1, Ordering::Relaxed);
        let path = std::env::temp_dir().join(format!(
            "image-optimizer-{}-{label}-{n}-{nanos}",
            std::process::id()
        ));
        fs::create_dir_all(&path).map_err(|err| err.to_string())?;
        Ok(Self { path })
    }
}

impl Drop for Scratch {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.path);
    }
}

pub fn recommend_file(
    tools: &ToolPaths,
    settings: &Settings,
    src: &Path,
    info: &ImageInfo,
    cancel: &CancelFlag,
) -> Result<Recommendation, String> {
    let (has_alpha, color_count) = if matches!(info.format, SourceFormat::Jpeg | SourceFormat::Heif)
    {
        (info.has_alpha, None)
    } else {
        let image = image::open(src).map_err(|err| err.to_string())?;
        let (alpha, count) = analyze::scan_image(&image, 256);
        (alpha || info.has_alpha, Some(count))
    };
    let (photo, encodes) = model::encodes_for(
        info.format,
        has_alpha,
        color_count,
        info.width,
        info.height,
        settings.webp_lossless,
        settings.webp_allowed,
    );
    let scratch = Scratch::new("recommend")?;
    let mut sizes = Vec::new();
    for encode in encodes {
        if cancel.is_cancelled() {
            return Err("Cancelled".to_string());
        }
        let final_path = scratch
            .path
            .join(encode.label().replace(' ', "-"))
            .join(output_name(src, encode));
        let outcome = encode_one(tools, settings, src, info, encode, &final_path, cancel)?;
        sizes.push((encode, outcome.output_bytes));
    }
    let decision = model::pick(info.bytes, photo, &sizes, settings.max_file_bytes());
    Ok(Recommendation {
        decision,
        sizes,
        photo,
    })
}

/// `file_name` is one path segment from [`plan_output_names`].
pub fn output_file_path(output_dir: &Path, file_name: &str) -> Result<PathBuf, String> {
    bare_file_name(file_name)?;
    Ok(output_dir.join(file_name))
}

/// Write to `final_path`. The parent directory is created. An existing file there is replaced.
pub fn optimize_to(
    tools: &ToolPaths,
    settings: &Settings,
    src: &Path,
    info: &ImageInfo,
    encode: Encode,
    final_path: &Path,
    cancel: &CancelFlag,
) -> Result<OptimizeOutcome, String> {
    encode_one(tools, settings, src, info, encode, final_path, cancel)
}

/// Encode WebP in a temp directory and return its size. The file is deleted.
pub fn measure_webp(
    tools: &ToolPaths,
    settings: &Settings,
    src: &Path,
    info: &ImageInfo,
    mode: WebpMode,
    cancel: &CancelFlag,
) -> Result<u64, String> {
    let scratch = Scratch::new("webp-hint")?;
    let final_path = scratch
        .path
        .join("webp")
        .join(output_name(src, Encode::Webp(mode)));
    let outcome = encode_one(
        tools,
        settings,
        src,
        info,
        Encode::Webp(mode),
        &final_path,
        cancel,
    )?;
    Ok(outcome.output_bytes)
}

fn encode_one(
    tools: &ToolPaths,
    settings: &Settings,
    src: &Path,
    info: &ImageInfo,
    encode: Encode,
    final_path: &Path,
    cancel: &CancelFlag,
) -> Result<OptimizeOutcome, String> {
    if cancel.is_cancelled() {
        return Err("Cancelled".to_string());
    }
    if let Some(parent) = final_path.parent() {
        if !parent.as_os_str().is_empty() {
            fs::create_dir_all(parent).map_err(|err| err.to_string())?;
        }
    }
    refuse_heif_output(final_path)?;
    if same_file(src, final_path) {
        return Err("Refusing to overwrite the original".to_string());
    }
    let scratch = Scratch::new("encode")?;
    let mut outcome = if let Some(limit) = settings.max_file_bytes() {
        if final_path.exists() {
            fs::remove_file(final_path).map_err(|err| err.to_string())?;
        }
        encode_under(
            &EncodeJob {
                tools,
                settings,
                src,
                info,
                encode,
                scratch: &scratch,
                cancel,
            },
            final_path,
            limit,
        )?
    } else {
        let mut note = String::new();
        let input = materialize_input(
            tools, src, info, settings, encode, &scratch, None, cancel, &mut note,
        )?;
        if same_file(src, final_path) {
            return Err("Refusing to overwrite the original".to_string());
        }
        if final_path.exists() {
            fs::remove_file(final_path).map_err(|err| err.to_string())?;
        }

        let mut commands = Vec::new();
        let output_bytes = match encode {
            Encode::Jpeg => {
                let staging = scratch.path.join("jpeg-out");
                fs::create_dir_all(&staging).map_err(|err| err.to_string())?;
                let args = commands::jpegoptim_args(settings, &input, &staging);
                commands.push(display_command(&tools.jpegoptim, &args));
                run_tool(cancel, &tools.jpegoptim, &args)?;
                let produced = staging.join(input.file_name().unwrap_or_default());
                copy_file(
                    if produced.is_file() {
                        &produced
                    } else {
                        &input
                    },
                    final_path,
                )?
            }
            Encode::Png => {
                let args = commands::pngcrush_args(settings, &input, final_path);
                commands.push(display_command(&tools.pngcrush, &args));
                run_tool(cancel, &tools.pngcrush, &args)?;
                file_len(final_path)?
            }
            Encode::Webp(mode) => {
                let args = commands::cwebp_args(settings, mode, &input, final_path);
                commands.push(display_command(&tools.cwebp, &args));
                run_tool(cancel, &tools.cwebp, &args)?;
                file_len(final_path)?
            }
        };
        if !final_path.is_file() {
            return Err(format!("{} did not write an output file", encode.label()));
        }
        OptimizeOutcome {
            output_path: final_path.to_path_buf(),
            output_bytes,
            commands,
            note,
        }
    };
    note_saved_as(&mut outcome.note, src, encode, final_path);
    Ok(outcome)
}

/// Stop if a bug keeps producing the same long side.
const MAX_SIZE_ATTEMPTS: u32 = 24;

struct Produced {
    path: PathBuf,
    bytes: u64,
    width: u32,
    height: u32,
    commands: Vec<String>,
    note: String,
}

struct ToolRun {
    path: PathBuf,
    bytes: u64,
    commands: Vec<String>,
}

fn push_note(note: &mut String, text: &str) {
    if text.is_empty() {
        return;
    }
    if !note.is_empty() {
        note.push_str("; ");
    }
    note.push_str(text);
}

/// The size tool can undershoot the quality floor. A result more than about
/// 5% smaller than the floor encode got there by going below that quality.
fn meets_quality_floor(sized: u64, floor_bytes: u64) -> bool {
    sized >= floor_bytes.saturating_sub(floor_bytes / 20)
}

struct EncodeJob<'a> {
    tools: &'a ToolPaths,
    settings: &'a Settings,
    src: &'a Path,
    info: &'a ImageInfo,
    encode: Encode,
    scratch: &'a Scratch,
    cancel: &'a CancelFlag,
}

fn encode_under(
    job: &EncodeJob<'_>,
    final_path: &Path,
    limit: u64,
) -> Result<OptimizeOutcome, String> {
    let mut edge = if job.settings.resize_enabled {
        Some(job.settings.resize_max_edge.max(1))
    } else {
        None
    };
    let mut best: Option<Produced> = None;
    for step in 0..MAX_SIZE_ATTEMPTS {
        if job.cancel.is_cancelled() {
            return Err("Cancelled".to_string());
        }
        let produced = encode_attempt(job, edge, step, limit)?;
        let dims = (produced.width, produced.height);
        let bytes = produced.bytes;
        if bytes <= limit {
            best = Some(produced);
            break;
        }
        if best.as_ref().map(|item| bytes < item.bytes).unwrap_or(true) {
            best = Some(produced);
        }
        edge = match settings::next_long_edge(dims.0, dims.1) {
            Some(next) => Some(next),
            None => break,
        };
    }
    let best = best.ok_or_else(|| "no output file".to_string())?;
    let bytes = copy_file(&best.path, final_path)?;
    let mut note = best.note;
    let fit = if bytes <= limit {
        settings::fits_note(job.settings.max_file_kb)
    } else {
        settings::missed_fit_note(job.settings.max_file_kb)
    };
    push_note(&mut note, &fit);
    Ok(OptimizeOutcome {
        output_path: final_path.to_path_buf(),
        output_bytes: bytes,
        commands: best.commands,
        note,
    })
}

fn encode_attempt(
    job: &EncodeJob<'_>,
    edge: Option<u32>,
    step: u32,
    limit: u64,
) -> Result<Produced, String> {
    let dir = job.scratch.path.join(format!("step-{step}"));
    fs::create_dir_all(&dir).map_err(|err| err.to_string())?;
    let mut note = String::new();
    let input = materialize_input(
        job.tools,
        job.src,
        job.info,
        job.settings,
        job.encode,
        job.scratch,
        edge,
        job.cancel,
        &mut note,
    )?;
    let run = match job.encode {
        Encode::Jpeg if !job.settings.jpeg_lossless => {
            fit_lossy_jpeg(job.tools, job.settings, &input, &dir, limit, job.cancel)?
        }
        Encode::Webp(WebpMode::Lossy) => {
            fit_lossy_webp(job.tools, job.settings, &input, &dir, limit, job.cancel)?
        }
        _ => run_standard(
            job.tools,
            job.settings,
            job.encode,
            &input,
            &dir,
            job.cancel,
        )?,
    };
    let (width, height) =
        image::image_dimensions(&run.path).unwrap_or((job.info.width, job.info.height));
    Ok(Produced {
        path: run.path,
        bytes: run.bytes,
        width,
        height,
        commands: run.commands,
        note,
    })
}

fn fit_lossy_jpeg(
    tools: &ToolPaths,
    settings: &Settings,
    input: &Path,
    dir: &Path,
    limit: u64,
    cancel: &CancelFlag,
) -> Result<ToolRun, String> {
    let cap = settings.jpeg_quality.min(100);
    let floor = settings.lossy_floor(cap);
    let cap_dir = dir.join("cap");
    let cap_args = commands::jpegoptim_at_quality(settings, input, &cap_dir, cap);
    let capped = run_jpeg(tools, cancel, &cap_args, input, &cap_dir)?;
    if capped.bytes <= limit || floor == cap {
        return Ok(capped);
    }
    let sized_dir = dir.join("sized");
    let sized_args = commands::jpegoptim_args(settings, input, &sized_dir);
    let sized = run_jpeg(tools, cancel, &sized_args, input, &sized_dir)?;
    let floor_dir = dir.join("floor");
    let floor_args = commands::jpegoptim_at_quality(settings, input, &floor_dir, floor);
    let floor_run = run_jpeg(tools, cancel, &floor_args, input, &floor_dir)?;
    if sized.bytes <= limit && meets_quality_floor(sized.bytes, floor_run.bytes) {
        Ok(sized)
    } else {
        Ok(floor_run)
    }
}

fn fit_lossy_webp(
    tools: &ToolPaths,
    settings: &Settings,
    input: &Path,
    dir: &Path,
    limit: u64,
    cancel: &CancelFlag,
) -> Result<ToolRun, String> {
    let cap = settings.webp_quality.min(100);
    let floor = settings.lossy_floor(cap);
    let cap_path = dir.join("cap.webp");
    let cap_args = commands::cwebp_at_quality(settings, input, &cap_path, cap);
    let capped = run_webp(tools, cancel, &cap_args, &cap_path)?;
    if capped.bytes <= limit || floor == cap {
        return Ok(capped);
    }
    let sized_path = dir.join("sized.webp");
    let sized_args = commands::cwebp_args(settings, WebpMode::Lossy, input, &sized_path);
    let sized = run_webp(tools, cancel, &sized_args, &sized_path)?;
    let floor_path = dir.join("floor.webp");
    let floor_args = commands::cwebp_at_quality(settings, input, &floor_path, floor);
    let floor_run = run_webp(tools, cancel, &floor_args, &floor_path)?;
    if sized.bytes <= limit && meets_quality_floor(sized.bytes, floor_run.bytes) {
        Ok(sized)
    } else {
        Ok(floor_run)
    }
}

fn run_standard(
    tools: &ToolPaths,
    settings: &Settings,
    encode: Encode,
    input: &Path,
    dir: &Path,
    cancel: &CancelFlag,
) -> Result<ToolRun, String> {
    match encode {
        Encode::Jpeg => {
            let staging = dir.join("jpeg");
            let args = commands::jpegoptim_args(settings, input, &staging);
            run_jpeg(tools, cancel, &args, input, &staging)
        }
        Encode::Png => {
            let dest = dir.join("result.png");
            let args = commands::pngcrush_args(settings, input, &dest);
            let command = display_command(&tools.pngcrush, &args);
            run_tool(cancel, &tools.pngcrush, &args)?;
            Ok(ToolRun {
                bytes: file_len(&dest)?,
                path: dest,
                commands: vec![command],
            })
        }
        Encode::Webp(mode) => {
            let dest = dir.join("result.webp");
            let args = commands::cwebp_args(settings, mode, input, &dest);
            run_webp(tools, cancel, &args, &dest)
        }
    }
}

fn run_jpeg(
    tools: &ToolPaths,
    cancel: &CancelFlag,
    args: &[String],
    input: &Path,
    staging: &Path,
) -> Result<ToolRun, String> {
    fs::create_dir_all(staging).map_err(|err| err.to_string())?;
    let command = display_command(&tools.jpegoptim, args);
    run_tool(cancel, &tools.jpegoptim, args)?;
    let produced = staging.join(input.file_name().unwrap_or_default());
    let source = if produced.is_file() {
        produced
    } else {
        input.to_path_buf()
    };
    let dest = staging.join("result.jpg");
    let bytes = if source == dest {
        file_len(&dest)?
    } else {
        copy_file(&source, &dest)?
    };
    Ok(ToolRun {
        path: dest,
        bytes,
        commands: vec![command],
    })
}

fn run_webp(
    tools: &ToolPaths,
    cancel: &CancelFlag,
    args: &[String],
    dest: &Path,
) -> Result<ToolRun, String> {
    let command = display_command(&tools.cwebp, args);
    run_tool(cancel, &tools.cwebp, args)?;
    Ok(ToolRun {
        bytes: file_len(dest)?,
        path: dest.to_path_buf(),
        commands: vec![command],
    })
}

fn materialize_input(
    tools: &ToolPaths,
    src: &Path,
    info: &ImageInfo,
    settings: &Settings,
    encode: Encode,
    scratch: &Scratch,
    edge: Option<u32>,
    cancel: &CancelFlag,
    note: &mut String,
) -> Result<PathBuf, String> {
    // `Some` is a forced long side (the size loop). `None` keeps the resize checkbox.
    let resize_edge = match edge {
        Some(edge) => Some(edge.max(1)),
        None if settings.resize_enabled => Some(settings.resize_max_edge),
        None => None,
    };
    let from_heif = info.format == SourceFormat::Heif;
    // HEIC is decoded to a PNG first. JPEG output is written from those pixels.
    // PNG and WebP can use the decoded file directly when nothing is resized.
    let work = if from_heif {
        let decoded = decoded_heif_png(tools, src, scratch, cancel)?;
        if resize_edge.is_none() && !matches!(encode, Encode::Jpeg) {
            return Ok(decoded);
        }
        decoded
    } else {
        src.to_path_buf()
    };
    let pass_through = !from_heif
        && resize_edge.is_none()
        && match encode {
            Encode::Jpeg => info.format == SourceFormat::Jpeg,
            Encode::Png => info.format == SourceFormat::Png,
            Encode::Webp(_) => true,
        };
    if pass_through {
        return Ok(src.to_path_buf());
    }

    let (image, profile, exif) = load_meta(&work, from_heif)?;
    let (width, height) = (image.width(), image.height());
    let image = if let Some(edge) = resize_edge {
        let (nw, nh) = model::fit(width, height, edge);
        if nw != width || nh != height {
            push_note(note, &format!("resized to {nw}x{nh}"));
            image.resize(nw, nh, image::imageops::FilterType::Lanczos3)
        } else {
            image
        }
    } else {
        image
    };

    match encode {
        Encode::Jpeg => {
            if image.color().has_alpha() {
                push_note(note, "alpha flattened onto white");
            }
            let path = scratch.path.join("input.jpg");
            write_jpeg(
                &image,
                &path,
                100,
                profile.as_deref(),
                if from_heif { exif.as_deref() } else { None },
            )?;
            Ok(path)
        }
        Encode::Png | Encode::Webp(_) => {
            let path = scratch.path.join("input.png");
            write_png(&image, &path, profile.as_deref())?;
            Ok(path)
        }
    }
}

fn decoded_heif_png(
    tools: &ToolPaths,
    src: &Path,
    scratch: &Scratch,
    cancel: &CancelFlag,
) -> Result<PathBuf, String> {
    let dest = scratch.path.join("heif-decoded.png");
    if dest.is_file() {
        return Ok(dest);
    }
    let args = crate::heif::decode_args(src, &dest);
    run_tool(cancel, &tools.heif_dec, &args)?;
    if !dest.is_file() {
        return Err("heif-dec did not write a PNG".to_string());
    }
    Ok(dest)
}

/// Decode pixels, apply the Exif orientation, and keep the ICC profile.
/// Stripping metadata later can drop the orientation tag. The pixels are
/// turned upright first, and the profile stays with them so colors do not shift.
/// `keep_exif` is set for a decoded HEIC photo so location data survives until
/// a style that strips metadata removes it.
fn load_meta(
    path: &Path,
    keep_exif: bool,
) -> Result<(DynamicImage, Option<Vec<u8>>, Option<Vec<u8>>), String> {
    let reader = image::ImageReader::open(path)
        .map_err(|err| err.to_string())?
        .with_guessed_format()
        .map_err(|err| err.to_string())?;
    let mut decoder = reader.into_decoder().map_err(|err| err.to_string())?;
    let profile = decoder
        .icc_profile()
        .ok()
        .flatten()
        .filter(|bytes| !bytes.is_empty());
    let exif = if keep_exif {
        decoder
            .exif_metadata()
            .ok()
            .flatten()
            .filter(|bytes| !bytes.is_empty())
    } else {
        None
    };
    let orientation = decoder
        .orientation()
        .unwrap_or(image::metadata::Orientation::NoTransforms);
    let mut image = DynamicImage::from_decoder(decoder).map_err(|err| err.to_string())?;
    image.apply_orientation(orientation);
    Ok((image, profile, exif))
}

fn write_jpeg(
    image: &DynamicImage,
    path: &Path,
    quality: u8,
    icc: Option<&[u8]>,
    exif: Option<&[u8]>,
) -> Result<(), String> {
    // JpegEncoder has no subsampling control. It writes 4:4:4. A later
    // lossy jpegoptim --max recompresses that to libjpeg's default 4:2:0.
    let rgb = flatten_rgb(image);
    let file = fs::File::create(path).map_err(|err| err.to_string())?;
    let mut encoder = JpegEncoder::new_with_quality(BufWriter::new(file), quality);
    if let Some(profile) = icc {
        encoder
            .set_icc_profile(profile.to_vec())
            .map_err(|err| err.to_string())?;
    }
    if let Some(exif) = exif {
        encoder
            .set_exif_metadata(exif.to_vec())
            .map_err(|err| err.to_string())?;
    }
    encoder
        .write_image(
            rgb.as_raw(),
            rgb.width(),
            rgb.height(),
            ExtendedColorType::Rgb8,
        )
        .map_err(|err| err.to_string())
}

fn write_png(image: &DynamicImage, path: &Path, icc: Option<&[u8]>) -> Result<(), String> {
    let file = fs::File::create(path).map_err(|err| err.to_string())?;
    let mut encoder = image::codecs::png::PngEncoder::new(BufWriter::new(file));
    if let Some(profile) = icc {
        encoder
            .set_icc_profile(profile.to_vec())
            .map_err(|err| err.to_string())?;
    }
    image
        .write_with_encoder(encoder)
        .map_err(|err| err.to_string())
}

fn flatten_rgb(image: &DynamicImage) -> image::RgbImage {
    if !image.color().has_alpha() {
        return image.to_rgb8();
    }
    let rgba = image.to_rgba8();
    image::RgbImage::from_fn(rgba.width(), rgba.height(), |x, y| {
        let pixel = rgba.get_pixel(x, y);
        let alpha = pixel[3] as u32;
        let blend = |channel: u8| ((channel as u32 * alpha + 255 * (255 - alpha)) / 255) as u8;
        image::Rgb([blend(pixel[0]), blend(pixel[1]), blend(pixel[2])])
    })
}

pub fn output_name(src: &Path, encode: Encode) -> String {
    let stem = src
        .file_stem()
        .and_then(|stem| stem.to_str())
        .unwrap_or("image");
    let source_ext = src.extension().and_then(|ext| ext.to_str()).unwrap_or("");
    format!("{stem}.{}", encode.extension(source_ext))
}

/// One item in a batch. `encode` is absent when the item writes nothing.
#[derive(Clone, Copy, Debug)]
pub struct OutputRequest<'a> {
    pub src: &'a Path,
    pub encode: Option<Encode>,
}

/// The file name [`plan_output_names`] chose for one item.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct PlannedOutput {
    /// Name inside the output folder. Absent when the item writes nothing.
    pub file_name: Option<String>,
    /// True when `file_name` is not the name this file would have on its own.
    pub renamed: bool,
}

/// Names for one batch, in list order, before any worker writes.
///
/// The first item keeps the plain name. A later item that would use the same
/// name gets ` (2)`, then ` (3)`, on the stem. Names already in the output
/// folder are ignored, so running the same batch again repeats these names
/// and the workers replace those files.
///
/// Comparison ignores ASCII case. On Windows `Photo.jpg` and `photo.jpg` are
/// one path, and a batch must not overwrite itself there.
pub fn plan_output_names(items: &[OutputRequest<'_>]) -> Vec<PlannedOutput> {
    let mut used = HashSet::new();
    items
        .iter()
        .map(|item| plan_one_output(item, &mut used))
        .collect()
}

fn plan_one_output(item: &OutputRequest<'_>, used: &mut HashSet<String>) -> PlannedOutput {
    let Some(encode) = item.encode else {
        return PlannedOutput {
            file_name: None,
            renamed: false,
        };
    };
    let natural = output_name(item.src, encode);
    let file_name = disambiguate_name(&natural, used);
    let renamed = file_name != natural;
    PlannedOutput {
        file_name: Some(file_name),
        renamed,
    }
}

fn disambiguate_name(natural: &str, used: &mut HashSet<String>) -> String {
    if reserve_name(natural, used) {
        return natural.to_string();
    }
    let (stem, ext) = split_output_name(natural);
    let mut n = 2u32;
    loop {
        let candidate = numbered_name(stem, ext, n);
        if reserve_name(&candidate, used) {
            return candidate;
        }
        let Some(next) = n.checked_add(1) else {
            let fallback = format!("{natural}-{}", used.len());
            let _ = reserve_name(&fallback, used);
            return fallback;
        };
        n = next;
    }
}

fn reserve_name(name: &str, used: &mut HashSet<String>) -> bool {
    used.insert(name.to_ascii_lowercase())
}

fn split_output_name(name: &str) -> (&str, &str) {
    match name.rsplit_once('.') {
        Some((stem, ext)) if !stem.is_empty() && !ext.is_empty() => (stem, ext),
        _ => (name, ""),
    }
}

fn numbered_name(stem: &str, ext: &str, n: u32) -> String {
    if ext.is_empty() {
        format!("{stem} ({n})")
    } else {
        format!("{stem} ({n}).{ext}")
    }
}

fn note_saved_as(note: &mut String, src: &Path, encode: Encode, final_path: &Path) {
    let Some(actual) = final_path.file_name().and_then(|name| name.to_str()) else {
        return;
    };
    if actual != output_name(src, encode) {
        push_note(note, &format!("Saved as {actual}"));
    }
}

fn bare_file_name(name: &str) -> Result<(), String> {
    if name.is_empty()
        || name == "."
        || name == ".."
        || name.contains('/')
        || name.contains('\\')
        || name.contains('\0')
    {
        return Err("output name must be a file name".to_string());
    }
    Ok(())
}

pub fn effective_encode(
    choice: crate::model::RowChoice,
    recommendation: Option<&Recommendation>,
    format: SourceFormat,
    has_alpha: bool,
    webp_lossless: bool,
    allow_webp: bool,
) -> Result<Option<Encode>, String> {
    use crate::model::RowChoice;
    let encode = match choice {
        RowChoice::Skip => return Ok(None),
        RowChoice::Jpeg => Encode::Jpeg,
        RowChoice::Png => Encode::Png,
        RowChoice::Webp => Encode::Webp(model::webp_chip_mode(has_alpha, webp_lossless)),
        RowChoice::Recommended => match recommendation.map(|rec| rec.decision) {
            Some(Decision::Keep) => return Ok(None),
            Some(Decision::Use(encode)) => encode,
            None => match format {
                SourceFormat::Jpeg => Encode::Jpeg,
                SourceFormat::Heif if !has_alpha => Encode::Jpeg,
                SourceFormat::Heif | SourceFormat::Png => Encode::Png,
                SourceFormat::Webp => Encode::Webp(model::webp_chip_mode(has_alpha, webp_lossless)),
            },
        },
    };
    Ok(Some(if allow_webp {
        encode
    } else {
        without_webp(encode, format, has_alpha)
    }))
}

fn without_webp(encode: Encode, format: SourceFormat, has_alpha: bool) -> Encode {
    if !matches!(encode, Encode::Webp(_)) {
        return encode;
    }
    if has_alpha || format == SourceFormat::Png {
        Encode::Png
    } else {
        Encode::Jpeg
    }
}

fn refuse_heif_output(path: &Path) -> Result<(), String> {
    let ext = path.extension().and_then(|ext| ext.to_str()).unwrap_or("");
    if ext.eq_ignore_ascii_case("heic") || ext.eq_ignore_ascii_case("heif") {
        return Err("Refusing to write a HEIC file".to_string());
    }
    Ok(())
}

fn same_file(left: &Path, right: &Path) -> bool {
    let left_name = left.file_name();
    let right_name = right.file_name();
    if left_name.is_none() || left_name != right_name {
        return false;
    }
    let left_parent = left.parent().and_then(|path| fs::canonicalize(path).ok());
    let right_parent = right.parent().and_then(|path| fs::canonicalize(path).ok());
    match (left_parent, right_parent) {
        (Some(left), Some(right)) => left == right,
        _ => false,
    }
}

fn copy_file(from: &Path, to: &Path) -> Result<u64, String> {
    fs::copy(from, to).map_err(|err| format!("copy to {}: {err}", to.display()))?;
    file_len(to)
}

fn file_len(path: &Path) -> Result<u64, String> {
    fs::metadata(path)
        .map(|meta| meta.len())
        .map_err(|err| err.to_string())
}

/// jpegoptim, pngcrush, and cwebp are console programs. On Windows, spawning
/// one opens a console window unless this flag is set.
#[cfg_attr(not(windows), allow(dead_code))]
const CREATE_NO_WINDOW: u32 = 0x0800_0000;

fn hide_console(cmd: &mut Command) {
    #[cfg(windows)]
    {
        use std::os::windows::process::CommandExt;
        cmd.creation_flags(CREATE_NO_WINDOW);
    }
    #[cfg(not(windows))]
    {
        let _ = cmd;
    }
}

fn run_tool(cancel: &CancelFlag, program: &Path, args: &[String]) -> Result<(), String> {
    if cancel.is_cancelled() {
        return Err("Cancelled".to_string());
    }
    let mut cmd = Command::new(program);
    cmd.args(args)
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped());
    hide_console(&mut cmd);
    if let Some(dir) = program.parent() {
        let mut paths = vec![dir.to_path_buf()];
        if let Ok(current) = std::env::var("LD_LIBRARY_PATH") {
            paths.push(PathBuf::from(current));
        }
        if let Ok(joined) = std::env::join_paths(paths) {
            cmd.env("LD_LIBRARY_PATH", joined);
        }
    }
    let child = cmd
        .spawn()
        .map_err(|err| format!("failed to start {}: {err}", program.display()))?;
    let pid = child.id();
    if let Ok(mut pids) = cancel.pids.lock() {
        pids.push(pid);
    }
    let output = child.wait_with_output().map_err(|err| err.to_string())?;
    if let Ok(mut pids) = cancel.pids.lock() {
        pids.retain(|running| *running != pid);
    }
    if cancel.is_cancelled() {
        return Err("Cancelled".to_string());
    }
    if output.status.success() {
        return Ok(());
    }
    let stderr = String::from_utf8_lossy(&output.stderr);
    let stdout = String::from_utf8_lossy(&output.stdout);
    let detail = format!("{stderr}{stdout}");
    let detail = detail.trim();
    let clipped: String = detail.chars().take(400).collect();
    Err(format!(
        "{} exited {} {}",
        program
            .file_name()
            .and_then(|n| n.to_str())
            .unwrap_or("tool"),
        output.status,
        clipped
    ))
}

fn kill_pid(pid: u32) {
    #[cfg(unix)]
    {
        let _ = Command::new("kill").arg(pid.to_string()).status();
    }
    #[cfg(windows)]
    {
        let mut cmd = Command::new("taskkill");
        cmd.args(["/PID", &pid.to_string(), "/F"]);
        hide_console(&mut cmd);
        let _ = cmd.status();
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn console_tools_do_not_get_their_own_window() {
        assert_eq!(CREATE_NO_WINDOW, 0x0800_0000);
    }

    #[test]
    fn output_name_keeps_jpeg_extension() {
        assert_eq!(
            output_name(Path::new("/tmp/Photo.JPEG"), Encode::Jpeg),
            "Photo.jpeg"
        );
        assert_eq!(
            output_name(Path::new("/tmp/Photo.png"), Encode::Jpeg),
            "Photo.jpg"
        );
        assert_eq!(
            output_name(Path::new("/tmp/Photo.jpg"), Encode::Webp(WebpMode::Lossy)),
            "Photo.webp"
        );
    }

    #[test]
    fn heic_output_names_are_never_heic() {
        for encode in [
            Encode::Jpeg,
            Encode::Png,
            Encode::Webp(WebpMode::Lossy),
            Encode::Webp(WebpMode::Lossless),
        ] {
            for source in ["IMG_0001.HEIC", "IMG_0001.heif", "IMG_0001.Heic"] {
                let name = output_name(Path::new(source), encode);
                let lower = name.to_ascii_lowercase();
                assert!(!lower.ends_with(".heic"), "{name}");
                assert!(!lower.ends_with(".heif"), "{name}");
            }
        }
        assert_eq!(
            output_name(Path::new("/tmp/IMG_0001.HEIC"), Encode::Jpeg),
            "IMG_0001.jpg"
        );
        assert_eq!(
            output_name(Path::new("/tmp/IMG_0001.heif"), Encode::Png),
            "IMG_0001.png"
        );
        assert!(refuse_heif_output(Path::new("out.heic")).is_err());
        assert!(refuse_heif_output(Path::new("out.jpg")).is_ok());
    }

    fn optimize_file(
        tools: &ToolPaths,
        settings: &Settings,
        src: &Path,
        info: &ImageInfo,
        encode: Encode,
        output_dir: &Path,
        cancel: &CancelFlag,
    ) -> Result<OptimizeOutcome, String> {
        let final_path = output_file_path(output_dir, &output_name(src, encode))?;
        optimize_to(tools, settings, src, info, encode, &final_path, cancel)
    }

    fn planned_names(items: &[OutputRequest<'_>]) -> Vec<Option<String>> {
        plan_output_names(items)
            .into_iter()
            .map(|item| item.file_name)
            .collect()
    }

    #[test]
    fn heic_and_jpeg_with_the_same_stem_do_not_share_an_output() {
        let planned = plan_output_names(&[
            OutputRequest {
                src: Path::new("IMG_0001.HEIC"),
                encode: Some(Encode::Jpeg),
            },
            OutputRequest {
                src: Path::new("IMG_0001.JPG"),
                encode: Some(Encode::Jpeg),
            },
        ]);
        assert_eq!(planned[0].file_name.as_deref(), Some("IMG_0001.jpg"));
        assert!(!planned[0].renamed);
        assert_eq!(planned[1].file_name.as_deref(), Some("IMG_0001 (2).jpg"));
        assert!(planned[1].renamed);
    }

    #[test]
    fn the_same_filename_in_two_folders_is_numbered_in_list_order() {
        let first = Path::new("2024/IMG_0001.jpg");
        let second = Path::new("2025/IMG_0001.jpg");
        let third = Path::new("2026/IMG_0001.jpg");
        let encode = Some(Encode::Jpeg);
        assert_eq!(
            planned_names(&[
                OutputRequest { src: first, encode },
                OutputRequest {
                    src: second,
                    encode
                },
                OutputRequest { src: third, encode },
            ]),
            vec![
                Some("IMG_0001.jpg".to_string()),
                Some("IMG_0001 (2).jpg".to_string()),
                Some("IMG_0001 (3).jpg".to_string()),
            ]
        );
        // The plain name follows list order, not the folder name.
        assert_eq!(
            planned_names(&[
                OutputRequest { src: third, encode },
                OutputRequest { src: first, encode },
            ]),
            vec![
                Some("IMG_0001.jpg".to_string()),
                Some("IMG_0001 (2).jpg".to_string()),
            ]
        );
    }

    #[test]
    fn png_and_jpeg_that_both_save_as_jpeg_get_distinct_names() {
        assert_eq!(
            planned_names(&[
                OutputRequest {
                    src: Path::new("photo.png"),
                    encode: Some(Encode::Jpeg),
                },
                OutputRequest {
                    src: Path::new("photo.jpg"),
                    encode: Some(Encode::Jpeg),
                },
            ]),
            vec![
                Some("photo.jpg".to_string()),
                Some("photo (2).jpg".to_string()),
            ]
        );
        assert_eq!(
            planned_names(&[
                OutputRequest {
                    src: Path::new("photo.png"),
                    encode: Some(Encode::Png),
                },
                OutputRequest {
                    src: Path::new("photo.jpg"),
                    encode: Some(Encode::Png),
                },
            ]),
            vec![
                Some("photo.png".to_string()),
                Some("photo (2).png".to_string()),
            ]
        );
        assert_eq!(
            planned_names(&[
                OutputRequest {
                    src: Path::new("photo.png"),
                    encode: Some(Encode::Png),
                },
                OutputRequest {
                    src: Path::new("photo.jpg"),
                    encode: Some(Encode::Jpeg),
                },
            ]),
            vec![Some("photo.png".to_string()), Some("photo.jpg".to_string()),]
        );
    }

    #[test]
    fn a_skipped_file_does_not_take_a_name() {
        assert_eq!(
            planned_names(&[
                OutputRequest {
                    src: Path::new("a/photo.jpg"),
                    encode: Some(Encode::Jpeg),
                },
                OutputRequest {
                    src: Path::new("b/photo.jpg"),
                    encode: None,
                },
                OutputRequest {
                    src: Path::new("c/photo.jpg"),
                    encode: Some(Encode::Jpeg),
                },
            ]),
            vec![
                Some("photo.jpg".to_string()),
                None,
                Some("photo (2).jpg".to_string()),
            ]
        );
    }

    #[test]
    fn names_that_differ_only_by_case_do_not_share_a_path() {
        assert_eq!(
            planned_names(&[
                OutputRequest {
                    src: Path::new("Photo.JPG"),
                    encode: Some(Encode::Jpeg),
                },
                OutputRequest {
                    src: Path::new("photo.jpg"),
                    encode: Some(Encode::Jpeg),
                },
            ]),
            vec![
                Some("Photo.jpg".to_string()),
                Some("photo (2).jpg".to_string()),
            ]
        );
    }

    #[test]
    fn planning_again_repeats_the_same_names_when_those_files_exist() {
        let dir = std::env::temp_dir().join(format!("io-plan-{}", std::process::id()));
        let _ = fs::remove_dir_all(&dir);
        let out = dir.join("optimized");
        fs::create_dir_all(&out).unwrap();
        fs::write(out.join("IMG_0001.jpg"), b"old").unwrap();
        fs::write(out.join("IMG_0001 (2).jpg"), b"old").unwrap();
        fs::write(out.join("IMG_0001 (3).jpg"), b"old").unwrap();
        let items = [
            OutputRequest {
                src: Path::new("2024/IMG_0001.jpg"),
                encode: Some(Encode::Jpeg),
            },
            OutputRequest {
                src: Path::new("2025/IMG_0001.jpg"),
                encode: Some(Encode::Jpeg),
            },
        ];
        let once = plan_output_names(&items);
        let twice = plan_output_names(&items);
        assert_eq!(once, twice);
        assert_eq!(once[0].file_name.as_deref(), Some("IMG_0001.jpg"));
        assert!(!once[0].renamed);
        assert_eq!(once[1].file_name.as_deref(), Some("IMG_0001 (2).jpg"));
        assert!(once[1].renamed);
        assert!(once.iter().all(|item| item
            .file_name
            .as_ref()
            .is_none_or(|name| !name.contains(" (3)"))));
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn output_names_cannot_leave_the_folder() {
        assert!(bare_file_name("IMG_0001 (2).jpg").is_ok());
        assert!(bare_file_name("../IMG_0001.jpg").is_err());
        assert!(bare_file_name(r"nested\IMG_0001.jpg").is_err());
        assert!(bare_file_name("..").is_err());
        assert!(bare_file_name("").is_err());
    }

    fn write_jpeg_fixture(path: &Path, quality: u8) {
        let image = image::RgbImage::from_fn(48, 48, |x, y| {
            image::Rgb([((x * 13 + y * 7) % 256) as u8, (x * 3) as u8, (y * 5) as u8])
        });
        let file = fs::File::create(path).unwrap();
        let encoder = JpegEncoder::new_with_quality(BufWriter::new(file), quality);
        encoder
            .write_image(image.as_raw(), 48, 48, ExtendedColorType::Rgb8)
            .unwrap();
    }

    fn write_png_fixture(path: &Path) {
        let image = image::RgbaImage::from_fn(32, 32, |x, y| {
            image::Rgba([x as u8, y as u8, 40, if x < 4 { 0 } else { 255 }])
        });
        image
            .save_with_format(path, image::ImageFormat::Png)
            .unwrap();
    }

    fn tools() -> Option<ToolPaths> {
        ToolPaths::from_dir(&PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("bin")).ok()
    }

    fn jpeg_sampling(path: &Path) -> Vec<(u8, u8)> {
        let bytes = fs::read(path).unwrap();
        let mut i = 0;
        while i + 4 < bytes.len() {
            if bytes[i] != 0xFF {
                i += 1;
                continue;
            }
            let marker = bytes[i + 1];
            // SOI, EOI, and restart markers have no length field.
            if marker == 0x00
                || marker == 0x01
                || marker == 0xD8
                || marker == 0xD9
                || (0xD0..=0xD7).contains(&marker)
            {
                i += 2;
                continue;
            }
            if marker == 0xDA {
                break;
            }
            let len = u16::from_be_bytes([bytes[i + 2], bytes[i + 3]]) as usize;
            if marker == 0xC0 || marker == 0xC2 {
                let count = bytes[i + 9] as usize;
                let mut samples = Vec::new();
                let mut at = i + 10;
                for _ in 0..count {
                    let factor = bytes[at + 1];
                    samples.push((factor >> 4, factor & 0x0F));
                    at += 3;
                }
                return samples;
            }
            i += 2 + len;
        }
        panic!("JPEG has no SOF marker");
    }

    #[test]
    fn lossy_jpeg_uses_420_sampling() {
        let Some(tools) = tools() else {
            return;
        };
        let dir = std::env::temp_dir().join(format!("io-420-{}", std::process::id()));
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(&dir).unwrap();
        let src = dir.join("photo.jpg");
        write_jpeg_fixture(&src, 95);
        let info = analyze::analyze(&src).unwrap();
        let out = dir.join("optimized");
        let outcome = optimize_file(
            &tools,
            &Settings::default(),
            &src,
            &info,
            Encode::Jpeg,
            &out,
            &CancelFlag::new(),
        )
        .unwrap();
        assert_eq!(
            jpeg_sampling(&outcome.output_path),
            vec![(2, 2), (1, 1), (1, 1)]
        );
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn jpeg_optimize_does_not_change_the_source() {
        let Some(tools) = tools() else {
            return;
        };
        let dir = std::env::temp_dir().join(format!("io-jpeg-{}", std::process::id()));
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(&dir).unwrap();
        let src = dir.join("photo.jpg");
        write_jpeg_fixture(&src, 95);
        let before = fs::read(&src).unwrap();
        let info = analyze::analyze(&src).unwrap();
        let out = dir.join("optimized");
        let outcome = optimize_file(
            &tools,
            &Settings::default(),
            &src,
            &info,
            Encode::Jpeg,
            &out,
            &CancelFlag::new(),
        )
        .unwrap();
        assert_eq!(fs::read(&src).unwrap(), before);
        assert!(outcome.output_path.is_file());
        assert!(
            outcome.commands.iter().any(|cmd| cmd.contains("--max=90")),
            "{:?}",
            outcome.commands
        );
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn measure_webp_leaves_the_source_and_drops_the_temp_file() {
        let Some(tools) = tools() else {
            return;
        };
        let dir = std::env::temp_dir().join(format!("io-measure-{}", std::process::id()));
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(&dir).unwrap();
        let src = dir.join("photo.jpg");
        write_jpeg_fixture(&src, 95);
        let before = fs::read(&src).unwrap();
        let info = analyze::analyze(&src).unwrap();
        let bytes = measure_webp(
            &tools,
            &Settings::default(),
            &src,
            &info,
            WebpMode::Lossy,
            &CancelFlag::new(),
        )
        .unwrap();
        assert!(bytes > 0);
        assert_eq!(fs::read(&src).unwrap(), before);
        assert!(dir.read_dir().unwrap().all(|entry| {
            entry
                .unwrap()
                .path()
                .extension()
                .is_none_or(|ext| ext != "webp")
        }));
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn recommend_jpeg_runs_jpegoptim_and_cwebp() {
        let Some(tools) = tools() else {
            return;
        };
        let dir = std::env::temp_dir().join(format!("io-rec-{}", std::process::id()));
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(&dir).unwrap();
        let src = dir.join("photo.jpg");
        write_jpeg_fixture(&src, 95);
        let before = fs::read(&src).unwrap();
        let info = analyze::analyze(&src).unwrap();
        let rec = recommend_file(
            &tools,
            &Settings::default(),
            &src,
            &info,
            &CancelFlag::new(),
        )
        .unwrap();
        assert_eq!(fs::read(&src).unwrap(), before);
        assert!(rec.sizes.iter().any(|(encode, _)| *encode == Encode::Jpeg));
        assert!(rec
            .sizes
            .iter()
            .any(|(encode, _)| matches!(encode, Encode::Webp(_))));
        assert!(rec.photo);
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn png_optimize_does_not_change_the_source() {
        let Some(tools) = tools() else {
            return;
        };
        let dir = std::env::temp_dir().join(format!("io-png-{}", std::process::id()));
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(&dir).unwrap();
        let src = dir.join("mark.png");
        write_png_fixture(&src);
        let before = fs::read(&src).unwrap();
        let info = analyze::analyze(&src).unwrap();
        assert!(info.has_alpha);
        let out = dir.join("optimized");
        let outcome = optimize_file(
            &tools,
            &Settings::default(),
            &src,
            &info,
            Encode::Png,
            &out,
            &CancelFlag::new(),
        )
        .unwrap();
        assert_eq!(fs::read(&src).unwrap(), before);
        assert!(outcome.output_path.is_file());
        assert!(outcome.commands.iter().any(|cmd| cmd.contains("-reduce")));
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn refuses_to_overwrite_the_original() {
        let Some(tools) = tools() else {
            return;
        };
        let dir = std::env::temp_dir().join(format!("io-guard-{}", std::process::id()));
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(&dir).unwrap();
        let src = dir.join("photo.jpg");
        write_jpeg_fixture(&src, 90);
        let info = analyze::analyze(&src).unwrap();
        let err = optimize_file(
            &tools,
            &Settings::default(),
            &src,
            &info,
            Encode::Jpeg,
            &dir,
            &CancelFlag::new(),
        )
        .unwrap_err();
        assert!(err.contains("overwrite"), "{err}");
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn a_rerun_replaces_the_same_planned_names() {
        let Some(tools) = tools() else {
            return;
        };
        let dir = std::env::temp_dir().join(format!("io-clash-{}", std::process::id()));
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(dir.join("2024")).unwrap();
        fs::create_dir_all(dir.join("2025")).unwrap();
        let older = dir.join("2024").join("IMG_0001.jpg");
        let newer = dir.join("2025").join("IMG_0001.jpg");
        let photo_png = dir.join("photo.png");
        let photo_jpg = dir.join("photo.jpg");
        write_jpeg_fixture(&older, 95);
        write_jpeg_fixture(&newer, 92);
        write_png_fixture(&photo_png);
        write_jpeg_fixture(&photo_jpg, 94);

        let sources = [&older, &newer, &photo_png, &photo_jpg];
        let requests: Vec<_> = sources
            .iter()
            .map(|src| OutputRequest {
                src: src.as_path(),
                encode: Some(Encode::Jpeg),
            })
            .collect();
        let planned = plan_output_names(&requests);
        assert_eq!(
            planned_names(&requests),
            vec![
                Some("IMG_0001.jpg".to_string()),
                Some("IMG_0001 (2).jpg".to_string()),
                Some("photo.jpg".to_string()),
                Some("photo (2).jpg".to_string()),
            ]
        );

        let out = dir.join("optimized");
        let settings = Settings::default();
        let cancel = CancelFlag::new();
        let mut notes = Vec::new();
        for (src, plan) in sources.iter().zip(&planned) {
            let info = analyze::analyze(src).unwrap();
            let name = plan.file_name.as_deref().unwrap();
            let outcome = optimize_to(
                &tools,
                &settings,
                src,
                &info,
                Encode::Jpeg,
                &output_file_path(&out, name).unwrap(),
                &cancel,
            )
            .unwrap();
            assert_eq!(outcome.output_path, out.join(name));
            notes.push(outcome.note);
        }
        assert!(
            !notes[0].contains("Saved as"),
            "plain name should stay quiet: {}",
            notes[0]
        );
        assert!(
            notes[1].contains("Saved as IMG_0001 (2).jpg"),
            "{}",
            notes[1]
        );
        assert!(notes[3].contains("Saved as photo (2).jpg"), "{}", notes[3]);

        for plan in &planned {
            fs::write(out.join(plan.file_name.as_deref().unwrap()), b"stale").unwrap();
        }
        let again = plan_output_names(&requests);
        assert_eq!(again, planned);
        for (src, plan) in sources.iter().zip(&again) {
            let info = analyze::analyze(src).unwrap();
            let name = plan.file_name.as_deref().unwrap();
            optimize_to(
                &tools,
                &settings,
                src,
                &info,
                Encode::Jpeg,
                &output_file_path(&out, name).unwrap(),
                &cancel,
            )
            .unwrap();
            assert_ne!(fs::read(out.join(name)).unwrap(), b"stale");
        }
        let mut written: Vec<_> = fs::read_dir(&out)
            .unwrap()
            .map(|entry| entry.unwrap().file_name().to_string_lossy().into_owned())
            .collect();
        written.sort();
        assert_eq!(
            written,
            vec![
                "IMG_0001 (2).jpg".to_string(),
                "IMG_0001.jpg".to_string(),
                "photo (2).jpg".to_string(),
                "photo.jpg".to_string(),
            ]
        );
        let _ = fs::remove_dir_all(&dir);
    }

    fn jpeg_frame(path: &Path) -> (bool, Vec<(u8, u8)>) {
        let bytes = fs::read(path).unwrap();
        let mut i = 0;
        while i + 4 < bytes.len() {
            if bytes[i] != 0xFF {
                i += 1;
                continue;
            }
            let marker = bytes[i + 1];
            if marker == 0x00
                || marker == 0x01
                || marker == 0xD8
                || marker == 0xD9
                || (0xD0..=0xD7).contains(&marker)
            {
                i += 2;
                continue;
            }
            if marker == 0xDA {
                break;
            }
            let len = u16::from_be_bytes([bytes[i + 2], bytes[i + 3]]) as usize;
            if marker == 0xC0 || marker == 0xC2 {
                let count = bytes[i + 9] as usize;
                let mut samples = Vec::new();
                let mut at = i + 10;
                for _ in 0..count {
                    let factor = bytes[at + 1];
                    samples.push((factor >> 4, factor & 0x0F));
                    at += 3;
                }
                return (marker == 0xC2, samples);
            }
            i += 2 + len;
        }
        panic!("JPEG has no SOF marker");
    }

    fn icc_profile(path: &Path) -> Option<Vec<u8>> {
        let mut decoder = image::ImageReader::open(path)
            .unwrap()
            .into_decoder()
            .unwrap();
        decoder.icc_profile().ok().flatten()
    }

    fn orientation_exif() -> Vec<u8> {
        // Little-endian TIFF, one Orientation tag, value 6 (rotate 90 CW).
        vec![
            0x49, 0x49, 0x2A, 0x00, 0x08, 0x00, 0x00, 0x00, 0x01, 0x00, 0x12, 0x01, 0x03, 0x00,
            0x01, 0x00, 0x00, 0x00, 0x06, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00,
        ]
    }

    fn insert_com(jpeg: &mut Vec<u8>, text: &str) {
        assert_eq!(&jpeg[..2], &[0xFF, 0xD8]);
        let payload = text.as_bytes();
        let mut com = vec![0xFF, 0xFE];
        com.extend_from_slice(&(payload.len() as u16 + 2).to_be_bytes());
        com.extend_from_slice(payload);
        jpeg.splice(2..2, com);
    }

    fn write_marked_jpeg(
        path: &Path,
        width: u32,
        height: u32,
        quality: u8,
        icc: &[u8],
        exif: &[u8],
    ) {
        let image = image::RgbImage::from_fn(width, height, |x, y| {
            if width != height && x < width / 2 {
                image::Rgb([255, 0, 0])
            } else if width != height {
                image::Rgb([0, 0, 255])
            } else {
                image::Rgb([((x * 3) % 256) as u8, ((y * 5) % 256) as u8, 40])
            }
        });
        let file = fs::File::create(path).unwrap();
        let mut encoder = JpegEncoder::new_with_quality(BufWriter::new(file), quality);
        encoder.set_icc_profile(icc.to_vec()).unwrap();
        if !exif.is_empty() {
            encoder.set_exif_metadata(exif.to_vec()).unwrap();
        }
        encoder
            .write_image(image.as_raw(), width, height, ExtendedColorType::Rgb8)
            .unwrap();
        if exif.is_empty() {
            let mut bytes = fs::read(path).unwrap();
            insert_com(&mut bytes, "GPSLatitude secret");
            fs::write(path, bytes).unwrap();
        }
    }

    #[test]
    fn email_effective_encode_never_returns_webp() {
        use crate::model::RowChoice;
        let webp = Encode::Webp(WebpMode::Lossy);
        let rec = Recommendation {
            decision: Decision::Use(webp),
            sizes: vec![(Encode::Jpeg, 80), (webp, 40)],
            photo: true,
        };
        let encode = effective_encode(
            RowChoice::Recommended,
            Some(&rec),
            SourceFormat::Jpeg,
            false,
            false,
            false,
        )
        .unwrap();
        assert_eq!(encode, Some(Encode::Jpeg));
        let alpha =
            effective_encode(RowChoice::Webp, None, SourceFormat::Png, true, false, false).unwrap();
        assert_eq!(alpha, Some(Encode::Png));
        let fallback = effective_encode(
            RowChoice::Recommended,
            None,
            SourceFormat::Webp,
            true,
            false,
            false,
        )
        .unwrap();
        assert_eq!(fallback, Some(Encode::Png));
    }

    #[test]
    fn email_photo_is_a_progressive_jpeg_at_1200_and_does_not_upscale() {
        let Some(tools) = tools() else {
            return;
        };
        let dir = std::env::temp_dir().join(format!("io-email-{}", std::process::id()));
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(&dir).unwrap();
        let settings = crate::settings::Preset::Email.baseline();

        let large = dir.join("wide.jpg");
        let wide = image::RgbImage::from_fn(1800, 900, |x, y| {
            image::Rgb([((x / 7) % 256) as u8, ((y / 3) % 256) as u8, 80])
        });
        let file = fs::File::create(&large).unwrap();
        let encoder = JpegEncoder::new_with_quality(BufWriter::new(file), 95);
        encoder
            .write_image(wide.as_raw(), 1800, 900, ExtendedColorType::Rgb8)
            .unwrap();
        let info = analyze::analyze(&large).unwrap();
        let out = dir.join("out-large");
        let outcome = optimize_file(
            &tools,
            &settings,
            &large,
            &info,
            Encode::Jpeg,
            &out,
            &CancelFlag::new(),
        )
        .unwrap();
        assert_eq!(
            outcome.output_path.extension().and_then(|ext| ext.to_str()),
            Some("jpg")
        );
        assert_eq!(
            image::image_dimensions(&outcome.output_path).unwrap(),
            (1200, 600)
        );
        assert!(
            outcome.note.contains("resized to 1200x600"),
            "{}",
            outcome.note
        );
        let (progressive, samples) = jpeg_frame(&outcome.output_path);
        assert!(progressive);
        assert_eq!(samples, vec![(2, 2), (1, 1), (1, 1)]);
        let command = outcome.commands.join(" ");
        assert!(command.contains("--max=85"), "{command}");
        assert!(command.contains("--all-progressive"), "{command}");
        assert!(command.contains("--strip-exif"), "{command}");
        assert!(command.contains("--keep-icc"), "{command}");
        assert!(!command.contains("cwebp"), "{command}");
        assert!(!command.contains("--strip-all"), "{command}");

        let small = dir.join("small.jpg");
        let tiny = image::RgbImage::from_fn(500, 400, |x, y| {
            image::Rgb([(x % 256) as u8, (y % 256) as u8, 20])
        });
        let file = fs::File::create(&small).unwrap();
        let encoder = JpegEncoder::new_with_quality(BufWriter::new(file), 95);
        encoder
            .write_image(tiny.as_raw(), 500, 400, ExtendedColorType::Rgb8)
            .unwrap();
        let info = analyze::analyze(&small).unwrap();
        let out = dir.join("out-small");
        let outcome = optimize_file(
            &tools,
            &settings,
            &small,
            &info,
            Encode::Jpeg,
            &out,
            &CancelFlag::new(),
        )
        .unwrap();
        assert_eq!(
            image::image_dimensions(&outcome.output_path).unwrap(),
            (500, 400)
        );
        assert!(!outcome.note.contains("resized"), "{}", outcome.note);
        assert!(jpeg_frame(&outcome.output_path).0);
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn email_keeps_the_color_profile_strips_location_and_turns_the_photo_upright() {
        let Some(tools) = tools() else {
            return;
        };
        let dir = std::env::temp_dir().join(format!("io-email-icc-{}", std::process::id()));
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(&dir).unwrap();
        let icc = b"EMAIL-ICC-PROFILE-KEEP-0123456789".to_vec();
        let src = dir.join("sideways.jpg");
        write_marked_jpeg(&src, 32, 16, 95, &icc, &orientation_exif());
        let mut bytes = fs::read(&src).unwrap();
        insert_com(&mut bytes, "GPSLatitude secret");
        fs::write(&src, &bytes).unwrap();
        assert!(fs::read(&src)
            .unwrap()
            .windows(11)
            .any(|w| w == b"GPSLatitude"));
        let info = analyze::analyze(&src).unwrap();
        assert_eq!((info.width, info.height), (32, 16));
        let out = dir.join("out");
        let outcome = optimize_file(
            &tools,
            &crate::settings::Preset::Email.baseline(),
            &src,
            &info,
            Encode::Jpeg,
            &out,
            &CancelFlag::new(),
        )
        .unwrap();
        assert_eq!(
            image::image_dimensions(&outcome.output_path).unwrap(),
            (16, 32)
        );
        let turned = image::open(&outcome.output_path).unwrap().to_rgb8();
        let pixel = turned.get_pixel(8, 4).0;
        assert!(pixel[0] > 200 && pixel[2] < 80, "{pixel:?}");
        assert_eq!(
            icc_profile(&outcome.output_path).as_deref(),
            Some(icc.as_slice())
        );
        let output = fs::read(&outcome.output_path).unwrap();
        assert!(!output.windows(11).any(|w| w == b"GPSLatitude"));
        let mut decoder = image::ImageReader::open(&outcome.output_path)
            .unwrap()
            .into_decoder()
            .unwrap();
        assert_eq!(
            decoder.orientation().unwrap(),
            image::metadata::Orientation::NoTransforms
        );
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn strip_keeps_icc_when_jpegoptim_sees_the_original() {
        let Some(tools) = tools() else {
            return;
        };
        let dir = std::env::temp_dir().join(format!("io-strip-icc-{}", std::process::id()));
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(&dir).unwrap();
        let icc = b"EMAIL-ICC-PROFILE-KEEP-0123456789".to_vec();
        let src = dir.join("photo.jpg");
        write_marked_jpeg(&src, 48, 48, 95, &icc, &[]);
        assert!(fs::read(&src)
            .unwrap()
            .windows(11)
            .any(|w| w == b"GPSLatitude"));
        let settings = Settings {
            strip_metadata: true,
            ..Settings::default()
        };
        let info = analyze::analyze(&src).unwrap();
        let out = dir.join("out");
        let outcome = optimize_file(
            &tools,
            &settings,
            &src,
            &info,
            Encode::Jpeg,
            &out,
            &CancelFlag::new(),
        )
        .unwrap();
        assert_eq!(
            icc_profile(&outcome.output_path).as_deref(),
            Some(icc.as_slice())
        );
        assert!(!fs::read(&outcome.output_path)
            .unwrap()
            .windows(11)
            .any(|w| w == b"GPSLatitude"));
        let command = outcome.commands.join(" ");
        assert!(command.contains("--keep-icc"), "{command}");
        assert!(!command.contains("--strip-icc"), "{command}");
        let _ = fs::remove_dir_all(&dir);
    }

    fn png_crc(data: &[u8]) -> u32 {
        let mut crc: u32 = 0xFFFF_FFFF;
        for &byte in data {
            crc ^= u32::from(byte);
            for _ in 0..8 {
                let mask = (crc & 1).wrapping_neg();
                crc = (crc >> 1) ^ (0xEDB8_8320 & mask);
            }
        }
        !crc
    }

    fn insert_png_text(png: &mut Vec<u8>, keyword: &str, text: &str) {
        let iend = png.windows(4).position(|window| window == b"IEND").unwrap();
        let mut data = Vec::new();
        data.extend(keyword.as_bytes());
        data.push(0);
        data.extend(text.as_bytes());
        let mut chunk = Vec::new();
        chunk.extend_from_slice(&(data.len() as u32).to_be_bytes());
        chunk.extend(b"tEXt");
        chunk.extend(&data);
        let crc = png_crc(&chunk[4..]);
        chunk.extend_from_slice(&crc.to_be_bytes());
        png.splice(iend - 4..iend - 4, chunk);
    }

    #[test]
    fn email_transparency_stays_png_and_never_considers_webp() {
        let Some(tools) = tools() else {
            return;
        };
        let dir = std::env::temp_dir().join(format!("io-email-png-{}", std::process::id()));
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(&dir).unwrap();
        let icc = fs::read(PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("src/fixtures/srgb.icc"))
            .unwrap();
        let src = dir.join("badge.png");
        // Large flat areas: lossless WebP beats pngcrush by much more than 8%.
        let image = image::RgbaImage::from_fn(900, 600, |x, y| {
            let clear = x < 40;
            let block = (200..500).contains(&x) && (80..400).contains(&y);
            let rgb = if block { [240, 80, 40] } else { [30, 90, 200] };
            image::Rgba([rgb[0], rgb[1], rgb[2], if clear { 0 } else { 255 }])
        });
        let file = fs::File::create(&src).unwrap();
        let mut encoder = image::codecs::png::PngEncoder::new(BufWriter::new(file));
        encoder.set_icc_profile(icc.clone()).unwrap();
        image::DynamicImage::ImageRgba8(image)
            .write_with_encoder(encoder)
            .unwrap();
        let mut bytes = fs::read(&src).unwrap();
        insert_png_text(&mut bytes, "Comment", "GPSLatitude secret");
        fs::write(&src, &bytes).unwrap();
        let info = analyze::analyze(&src).unwrap();
        assert!(info.has_alpha);

        let email = crate::settings::Preset::Email.baseline();
        let plain = Settings::default();
        let email_rec = recommend_file(&tools, &email, &src, &info, &CancelFlag::new()).unwrap();
        let plain_rec = recommend_file(&tools, &plain, &src, &info, &CancelFlag::new()).unwrap();
        assert!(plain_rec
            .sizes
            .iter()
            .any(|(encode, _)| matches!(encode, Encode::Webp(_))));
        assert!(email_rec
            .sizes
            .iter()
            .all(|(encode, _)| !matches!(encode, Encode::Webp(_))));
        assert_eq!(
            plain_rec.decision,
            Decision::Use(Encode::Webp(WebpMode::Lossless)),
            "transparency fixture should favor WebP: {:?}",
            plain_rec.sizes
        );
        assert!(!matches!(
            email_rec.decision,
            Decision::Use(Encode::Webp(_))
        ));
        assert!(matches!(
            email_rec.decision,
            Decision::Use(Encode::Png) | Decision::Keep
        ));

        let photo = dir.join("noise.jpg");
        let noise = image::RgbImage::from_fn(96, 96, |x, y| {
            image::Rgb([((x * 17 + y * 9) % 256) as u8, (x * 3) as u8, (y * 5) as u8])
        });
        let file = fs::File::create(&photo).unwrap();
        let encoder = JpegEncoder::new_with_quality(BufWriter::new(file), 95);
        encoder
            .write_image(noise.as_raw(), 96, 96, ExtendedColorType::Rgb8)
            .unwrap();
        let photo_info = analyze::analyze(&photo).unwrap();
        let email_photo =
            recommend_file(&tools, &email, &photo, &photo_info, &CancelFlag::new()).unwrap();
        let plain_photo =
            recommend_file(&tools, &plain, &photo, &photo_info, &CancelFlag::new()).unwrap();
        assert!(plain_photo
            .sizes
            .iter()
            .any(|(encode, _)| matches!(encode, Encode::Webp(_))));
        assert!(email_photo
            .sizes
            .iter()
            .all(|(encode, _)| !matches!(encode, Encode::Webp(_))));
        assert!(matches!(
            email_photo.decision,
            Decision::Keep | Decision::Use(Encode::Jpeg)
        ));
        let webp_bytes = plain_photo
            .sizes
            .iter()
            .find_map(|(encode, bytes)| matches!(encode, Encode::Webp(_)).then_some(*bytes))
            .expect("default compare includes WebP");
        let jpeg_bytes = plain_photo
            .sizes
            .iter()
            .find_map(|(encode, bytes)| (*encode == Encode::Jpeg).then_some(*bytes))
            .expect("default compare includes JPEG");
        assert!(
            webp_bytes * 100 + jpeg_bytes * 8 <= jpeg_bytes * 100,
            "fixture should favor WebP: webp {webp_bytes} jpeg {jpeg_bytes}"
        );
        assert_eq!(
            plain_photo.decision,
            Decision::Use(Encode::Webp(WebpMode::Lossy))
        );
        assert!(matches!(
            email_photo.decision,
            Decision::Keep | Decision::Use(Encode::Jpeg)
        ));

        let out = dir.join("png-out");
        let outcome = optimize_file(
            &tools,
            &email,
            &src,
            &info,
            Encode::Png,
            &out,
            &CancelFlag::new(),
        )
        .unwrap();
        assert_eq!(
            outcome.output_path.extension().and_then(|ext| ext.to_str()),
            Some("png")
        );
        assert!(!outcome
            .commands
            .iter()
            .any(|cmd| cmd.contains("-brute") || cmd.contains("cwebp")));
        assert!(outcome.commands.iter().any(|cmd| cmd.contains("-reduce")));
        let output = fs::read(&outcome.output_path).unwrap();
        assert!(!output.windows(11).any(|window| window == b"GPSLatitude"));
        assert_eq!(
            icc_profile(&outcome.output_path).as_deref(),
            Some(icc.as_slice())
        );
        let decoded = image::open(&outcome.output_path).unwrap().to_rgba8();
        assert!(decoded.pixels().any(|pixel| pixel[3] == 0));
        assert!(std::fs::read_dir(&out).unwrap().all(|entry| {
            entry
                .unwrap()
                .path()
                .extension()
                .is_none_or(|ext| ext != "webp")
        }));
        let _ = fs::remove_dir_all(&dir);
    }

    fn write_rgb(
        path: &Path,
        width: u32,
        height: u32,
        quality: u8,
        pixel: impl Fn(u32, u32) -> image::Rgb<u8>,
    ) {
        let image = image::RgbImage::from_fn(width, height, pixel);
        let file = fs::File::create(path).unwrap();
        let encoder = JpegEncoder::new_with_quality(BufWriter::new(file), quality);
        encoder
            .write_image(image.as_raw(), width, height, ExtendedColorType::Rgb8)
            .unwrap();
    }

    #[test]
    fn a_large_jpeg_fits_under_one_megabyte_without_dropping_below_the_floor() {
        let Some(tools) = tools() else {
            return;
        };
        let dir = std::env::temp_dir().join(format!("io-fit-jpeg-{}", std::process::id()));
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(&dir).unwrap();
        let src = dir.join("photo.jpg");
        // High-frequency color. Quality 90 stays over 1 MB; quality 60 fits.
        write_rgb(&src, 2000, 1400, 95, |x, y| {
            let n = x
                .wrapping_mul(13)
                .wrapping_add(y.wrapping_mul(29))
                .wrapping_mul(x ^ y.wrapping_add(3));
            image::Rgb([
                (n & 255) as u8,
                ((n >> 8) & 255) as u8,
                ((n >> 16) & 255) as u8,
            ])
        });
        let before = fs::read(&src).unwrap();
        let info = analyze::analyze(&src).unwrap();
        assert!(info.bytes > 1024 * 1024, "fixture should start over 1 MB");
        let plain = optimize_file(
            &tools,
            &Settings::default(),
            &src,
            &info,
            Encode::Jpeg,
            &dir.join("plain"),
            &CancelFlag::new(),
        )
        .unwrap();
        assert!(
            plain.output_bytes > 1024 * 1024,
            "quality 90 should still miss 1 MB, was {}",
            plain.output_bytes
        );
        let mut settings = Settings::default();
        settings.max_file_kb = 1024;
        let outcome = optimize_file(
            &tools,
            &settings,
            &src,
            &info,
            Encode::Jpeg,
            &dir.join("out"),
            &CancelFlag::new(),
        )
        .unwrap();
        assert_eq!(fs::read(&src).unwrap(), before);
        assert!(
            outcome.output_bytes <= 1024 * 1024,
            "{}",
            outcome.output_bytes
        );
        assert!(outcome.note.contains("fits under 1 MB"), "{}", outcome.note);
        let (width, height) = image::image_dimensions(&outcome.output_path).unwrap();
        let long = width.max(height);
        assert!(
            (1000..=2000).contains(&long),
            "stayed at or above 1000 px: {width}x{height}"
        );
        let floor = Settings {
            jpeg_quality: 60,
            max_file_kb: 0,
            resize_enabled: long < info.width.max(info.height),
            resize_max_edge: long,
            ..Settings::default()
        };
        let floor_out = optimize_file(
            &tools,
            &floor,
            &src,
            &info,
            Encode::Jpeg,
            &dir.join("floor"),
            &CancelFlag::new(),
        )
        .unwrap();
        assert!(
            outcome.output_bytes + outcome.output_bytes / 20 >= floor_out.output_bytes,
            "result {} went below the quality-60 file {}",
            outcome.output_bytes,
            floor_out.output_bytes
        );
        let command = outcome.commands.join(" ");
        assert!(
            command.contains("--size=") || command.contains("--max="),
            "{command}"
        );
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn a_large_png_fits_under_one_megabyte_by_shrinking() {
        let Some(tools) = tools() else {
            return;
        };
        let dir = std::env::temp_dir().join(format!("io-fit-png-{}", std::process::id()));
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(&dir).unwrap();
        let src = dir.join("drawing.png");
        // Smooth color plus a little grain. At full size pngcrush stays over 1 MB.
        // One shorter long side gets under it, and stays above 1000 px.
        let image = image::RgbImage::from_fn(2200, 1500, |x, y| {
            let xf = x as f32 / 2200.0;
            let yf = y as f32 / 1500.0;
            let mut v = 128.0
                + 40.0 * (xf * 90.0).sin()
                + 30.0 * (yf * 70.0).sin()
                + 20.0 * ((xf + yf) * 110.0).sin();
            let n =
                (x.wrapping_mul(17).wrapping_add(y.wrapping_mul(13)) ^ x.wrapping_mul(y)) & 0xff;
            v += ((n as i32) % 8 - 4) as f32;
            let v = v.round().clamp(0.0, 255.0) as u8;
            image::Rgb([v, v.saturating_add(20), 255 - v])
        });
        image
            .save_with_format(&src, image::ImageFormat::Png)
            .unwrap();
        let before = fs::read(&src).unwrap();
        let info = analyze::analyze(&src).unwrap();
        assert!(
            info.bytes > 1024 * 1024,
            "fixture should start over 1 MB, was {}",
            info.bytes
        );
        let mut settings = Settings::default();
        settings.max_file_kb = 1024;
        let outcome = optimize_file(
            &tools,
            &settings,
            &src,
            &info,
            Encode::Png,
            &dir.join("out"),
            &CancelFlag::new(),
        )
        .unwrap();
        assert_eq!(fs::read(&src).unwrap(), before);
        assert!(
            outcome.output_bytes <= 1024 * 1024,
            "{}",
            outcome.output_bytes
        );
        assert!(outcome.note.contains("fits under 1 MB"), "{}", outcome.note);
        assert!(outcome.note.contains("resized to"), "{}", outcome.note);
        let (width, height) = image::image_dimensions(&outcome.output_path).unwrap();
        let long = width.max(height);
        assert!(
            long < info.width.max(info.height),
            "{width}x{height} {}",
            outcome.output_bytes
        );
        assert!(long >= 1000, "{width}x{height}");
        assert_eq!(
            outcome.output_path.extension().and_then(|ext| ext.to_str()),
            Some("png")
        );
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn an_impossible_target_keeps_the_smallest_honest_version() {
        let Some(tools) = tools() else {
            return;
        };
        let dir = std::env::temp_dir().join(format!("io-fit-miss-{}", std::process::id()));
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(&dir).unwrap();
        let src = dir.join("noise.png");
        // Full RGB noise does not compress. At 1000 px it is still well over 500 KB.
        let image = image::RgbImage::from_fn(1200, 900, |x, y| {
            let n = x
                .wrapping_mul(1103515245)
                .wrapping_add(y.wrapping_mul(12345))
                .wrapping_mul(x ^ y.wrapping_add(9));
            image::Rgb([
                (n & 255) as u8,
                ((n >> 8) & 255) as u8,
                ((n >> 16) & 255) as u8,
            ])
        });
        image
            .save_with_format(&src, image::ImageFormat::Png)
            .unwrap();
        let before = fs::read(&src).unwrap();
        let info = analyze::analyze(&src).unwrap();
        let mut settings = Settings::default();
        settings.max_file_kb = 500;
        let outcome = optimize_file(
            &tools,
            &settings,
            &src,
            &info,
            Encode::Png,
            &dir.join("out"),
            &CancelFlag::new(),
        )
        .unwrap();
        assert_eq!(fs::read(&src).unwrap(), before);
        assert!(outcome.output_path.is_file());
        assert!(
            outcome.output_bytes > 500 * 1024,
            "{}",
            outcome.output_bytes
        );
        assert!(outcome.output_bytes < info.bytes, "kept a smaller copy");
        assert!(
            outcome.note.contains(
                "Couldn't get under 500 KB without going below 1000 px, saved the smallest version"
            ),
            "{}",
            outcome.note
        );
        let (width, height) = image::image_dimensions(&outcome.output_path).unwrap();
        assert!(width.max(height) >= 1000, "{width}x{height}");
        let at_floor_edge = Settings {
            max_file_kb: 0,
            resize_enabled: true,
            resize_max_edge: 1000,
            ..Settings::default()
        };
        let floor_edge = optimize_file(
            &tools,
            &at_floor_edge,
            &src,
            &info,
            Encode::Png,
            &dir.join("floor-edge"),
            &CancelFlag::new(),
        )
        .unwrap();
        assert!(
            outcome.output_bytes <= floor_edge.output_bytes,
            "saved {} which is larger than the 1000 px version {}",
            outcome.output_bytes,
            floor_edge.output_bytes
        );
        let _ = fs::remove_dir_all(&dir);
    }

    fn heic_fixture() -> PathBuf {
        PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("src/fixtures/iphone.heic")
    }

    fn no_heic_outputs(dir: &Path) {
        let found = std::fs::read_dir(dir).unwrap().any(|entry| {
            let name = entry.unwrap().file_name();
            let name = name.to_string_lossy().to_ascii_lowercase();
            name.ends_with(".heic") || name.ends_with(".heif")
        });
        assert!(!found, "a HEIC file was written in {}", dir.display());
    }

    #[test]
    fn iphone_heic_becomes_an_upright_jpeg_with_its_color_profile() {
        let Some(tools) = tools() else {
            return;
        };
        let src = heic_fixture();
        let bytes = fs::read(&src).unwrap();
        assert_eq!(
            analyze::sniff(&bytes[..64.min(bytes.len())]),
            Some(SourceFormat::Heif)
        );
        assert!(
            bytes.windows(11).any(|window| window == b"GPSLatitude"),
            "fixture should carry a location tag"
        );
        let info = analyze::analyze(&src).unwrap();
        assert_eq!(info.format, SourceFormat::Heif);
        assert!(!info.has_alpha);
        // Stored sideways (64x32) with a 90 degree turn. Display size is upright.
        assert_eq!((info.width, info.height), (32, 64));

        let dir = std::env::temp_dir().join(format!("io-heic-{}", std::process::id()));
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(&dir).unwrap();
        let icc = fs::read(PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("src/fixtures/srgb.icc"))
            .unwrap();

        let email = crate::settings::Preset::Email.baseline();
        let out = dir.join("email");
        let outcome = optimize_file(
            &tools,
            &email,
            &src,
            &info,
            Encode::Jpeg,
            &out,
            &CancelFlag::new(),
        )
        .unwrap();
        assert_eq!(
            outcome.output_path.extension().and_then(|ext| ext.to_str()),
            Some("jpg")
        );
        assert_eq!(
            image::image_dimensions(&outcome.output_path).unwrap(),
            (32, 64)
        );
        let turned = image::open(&outcome.output_path).unwrap().to_rgb8();
        let top = turned.get_pixel(16, 8).0;
        let bottom = turned.get_pixel(16, 48).0;
        assert!(
            top[0] > 200 && top[2] < 80,
            "top should be red, got {top:?}"
        );
        assert!(
            bottom[2] > 200 && bottom[0] < 80,
            "bottom should be blue, got {bottom:?}"
        );
        assert_eq!(
            icc_profile(&outcome.output_path).as_deref(),
            Some(icc.as_slice())
        );
        let output = fs::read(&outcome.output_path).unwrap();
        assert!(!output.windows(11).any(|window| window == b"GPSLatitude"));
        no_heic_outputs(&out);
        assert!(outcome.commands.iter().any(|cmd| cmd.contains("jpegoptim")));

        let mut keep = Settings::default();
        let kept = optimize_file(
            &tools,
            &keep,
            &src,
            &info,
            Encode::Jpeg,
            &dir.join("keep"),
            &CancelFlag::new(),
        )
        .unwrap();
        assert_eq!(
            icc_profile(&kept.output_path).as_deref(),
            Some(icc.as_slice())
        );
        assert!(fs::read(&kept.output_path)
            .unwrap()
            .windows(11)
            .any(|window| window == b"GPSLatitude"));
        no_heic_outputs(&dir.join("keep"));

        keep.max_file_kb = 500;
        let fitted = optimize_file(
            &tools,
            &keep,
            &src,
            &info,
            Encode::Jpeg,
            &dir.join("fit"),
            &CancelFlag::new(),
        )
        .unwrap();
        assert!(fitted.output_bytes <= 500 * 1024);
        assert!(fitted.note.contains("fits under"), "{}", fitted.note);
        assert_eq!(
            fitted.output_path.extension().and_then(|ext| ext.to_str()),
            Some("jpg")
        );
        no_heic_outputs(&dir.join("fit"));
        let _ = fs::remove_dir_all(&dir);
    }
}
