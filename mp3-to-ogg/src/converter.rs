use std::fs::{self, File};
use std::io::{BufWriter, Write};
use std::num::{NonZeroU8, NonZeroU32};
use std::path::{Path, PathBuf};
use std::sync::Mutex;
use std::sync::atomic::{AtomicUsize, Ordering};

use anyhow::{Context, Result, bail};
use symphonia::core::audio::{AudioBuffer, Signal};
use symphonia::core::codecs::{CODEC_TYPE_NULL, DecoderOptions};
use symphonia::core::errors::Error as SymphoniaError;
use symphonia::core::formats::FormatOptions;
use symphonia::core::io::MediaSourceStream;
use symphonia::core::meta::MetadataOptions;
use symphonia::core::probe::Hint;
use vorbis_rs::{VorbisBitrateManagementStrategy, VorbisEncoderBuilder};

const IO_BUFFER_BYTES: usize = 64 * 1024;

#[derive(Debug, Clone)]
pub struct ConversionStats {
    pub sample_rate: u32,
    pub channels: u8,
    pub total_frames: u64,
}

impl ConversionStats {
    pub fn duration_secs(&self) -> f64 {
        self.total_frames as f64 / self.sample_rate as f64
    }
}

#[derive(Debug, Clone)]
pub struct BatchProgress {
    pub completed: usize,
    pub total: usize,
    pub current_file: String,
}

#[derive(Debug, Clone)]
pub struct BatchSummary {
    pub total: usize,
    pub succeeded: usize,
    pub failed: Vec<(PathBuf, String)>,
}

#[derive(Debug, Default)]
struct CollectedFolder {
    /// MP3 paths relative to the source directory.
    files: Vec<PathBuf>,
    /// Relative paths of all subfolders, including empty ones.
    subdirs: Vec<PathBuf>,
}

pub fn validate_quality(quality: f32) -> Result<f32> {
    if !(-0.2..=1.0).contains(&quality) || quality.is_nan() {
        bail!("Quality must be between -0.2 and 1.0 (received: {quality})");
    }
    Ok(quality)
}

pub fn default_output_path(input: &Path) -> PathBuf {
    input.with_extension("ogg")
}

pub fn default_output_dir(input_dir: &Path) -> PathBuf {
    let name = input_dir
        .file_name()
        .and_then(|n| n.to_str())
        .unwrap_or("output");
    let target_name = format!("{name}_ogg");
    match input_dir.parent() {
        Some(parent) => parent.join(target_name),
        None => PathBuf::from(target_name),
    }
}

fn is_mp3_file(path: &Path) -> bool {
    path.extension()
        .and_then(|e| e.to_str())
        .is_some_and(|ext| ext.eq_ignore_ascii_case("mp3"))
}

fn collect_folder_contents(dir: &Path, recursive: bool) -> Result<CollectedFolder> {
    if !dir.is_dir() {
        bail!("The specified path is not a folder: {}", dir.display());
    }

    let mut collected = CollectedFolder::default();
    collect_recursive(dir, Path::new(""), recursive, &mut collected)?;
    collected.files.sort();
    collected.subdirs.sort();
    Ok(collected)
}

fn collect_recursive(
    root: &Path,
    rel_dir: &Path,
    recursive: bool,
    out: &mut CollectedFolder,
) -> Result<()> {
    let current_dir = if rel_dir.as_os_str().is_empty() {
        root.to_path_buf()
    } else {
        root.join(rel_dir)
    };

    let entries = fs::read_dir(&current_dir).with_context(|| {
        format!(
            "Cannot read folder contents: {}",
            current_dir.display()
        )
    })?;

    for entry in entries {
        let entry = entry.context("Failed to read folder entry")?;
        let file_type = entry.file_type().context("Failed to read entry type")?;
        let rel_path = rel_dir.join(entry.file_name());

        if file_type.is_dir() {
            if recursive {
                out.subdirs.push(rel_path.clone());
                collect_recursive(root, &rel_path, true, out)?;
            }
        } else if file_type.is_file() && is_mp3_file(&rel_path) {
            out.files.push(rel_path);
        }
    }

    Ok(())
}

fn encode_planar_block<W: Write>(
    encoder: &mut vorbis_rs::VorbisEncoder<W>,
    audio_buf: &AudioBuffer<f32>,
    channels: usize,
) -> Result<()> {
    let frames = audio_buf.frames();
    if frames == 0 {
        return Ok(());
    }

    let planes = audio_buf.planes();
    let plane_slices = planes.planes();

    if channels <= 8 {
        let mut stack_slices: [&[f32]; 8] = [&[]; 8];
        for (dst, src) in stack_slices.iter_mut().zip(plane_slices.iter()).take(channels) {
            *dst = &src[..frames];
        }
        encoder
            .encode_audio_block(&stack_slices[..channels])
            .context("Failed to encode audio block to Vorbis")?;
    } else {
        let heap_slices: Vec<&[f32]> = plane_slices
            .iter()
            .take(channels)
            .map(|plane| &plane[..frames])
            .collect();
        encoder
            .encode_audio_block(&heap_slices)
            .context("Failed to encode audio block to Vorbis")?;
    }

    Ok(())
}

pub fn convert_mp3_to_ogg(
    input_path: &Path,
    output_path: &Path,
    quality: f32,
) -> Result<ConversionStats> {
    let quality = validate_quality(quality)?;

    let input_file = File::open(input_path)
        .with_context(|| format!("Cannot open input file: {}", input_path.display()))?;
    let mss = MediaSourceStream::new(Box::new(input_file), Default::default());

    let mut hint = Hint::new();
    match input_path.extension().and_then(|e| e.to_str()) {
        Some(ext) => hint.with_extension(ext),
        None => hint.with_extension("mp3"),
    };

    let probed = symphonia::default::get_probe()
        .format(
            &hint,
            mss,
            &FormatOptions::default(),
            &MetadataOptions::default(),
        )
        .context("Cannot identify input file format")?;

    let mut format = probed.format;

    let track = format
        .tracks()
        .iter()
        .find(|t| t.codec_params.codec != CODEC_TYPE_NULL)
        .context("No audio track found in input file")?;

    let track_id = track.id;
    let codec_params = track.codec_params.clone();

    let sample_rate_raw = codec_params
        .sample_rate
        .context("Missing sample rate information (sample_rate)")?;
    let channels_raw = codec_params
        .channels
        .map(|c| c.count() as u8)
        .context("Missing channel count information")?;

    let sample_rate =
        NonZeroU32::new(sample_rate_raw).context("Invalid sample rate (0)")?;
    let channels =
        NonZeroU8::new(channels_raw).context("Invalid channel count (0)")?;

    let mut decoder = symphonia::default::get_codecs()
        .make(&codec_params, &DecoderOptions::default())
        .context("Failed to create MP3 decoder")?;

    if output_path.exists() {
        bail!("Output already exists: {}", output_path.display());
    }
    let parent = output_path.parent().filter(|p| !p.as_os_str().is_empty())
        .unwrap_or_else(|| Path::new("."));
    let mut temporary = tempfile::NamedTempFile::new_in(parent)
        .context("Cannot create temporary output file")?;
    let buffered_writer = BufWriter::with_capacity(IO_BUFFER_BYTES, temporary.as_file_mut());

    let mut encoder = VorbisEncoderBuilder::new(sample_rate, channels, buffered_writer)
        .context("Failed to initialize Vorbis encoder configuration")?
        .bitrate_management_strategy(VorbisBitrateManagementStrategy::QualityVbr {
            target_quality: quality,
        })
        .build()
        .context("Failed to start Vorbis encoder")?;

    let mut total_frames: u64 = 0;
    let mut conversion_buf: Option<AudioBuffer<f32>> = None;

    loop {
        let packet = match format.next_packet() {
            Ok(packet) => packet,
            Err(SymphoniaError::IoError(err))
                if err.kind() == std::io::ErrorKind::UnexpectedEof =>
            {
                break;
            }
            Err(SymphoniaError::ResetRequired) => {
                bail!("Stream requires a decoder reset (on-the-fly parameter changes are unsupported)");
            }
            Err(err) => return Err(err).context("Failed to read MP3 packet"),
        };

        if packet.track_id() != track_id {
            continue;
        }

        match decoder.decode(&packet) {
            Ok(decoded) => {
                let spec = *decoded.spec();
                let capacity = decoded.capacity() as u64;
                let buf =
                    conversion_buf.get_or_insert_with(|| AudioBuffer::<f32>::new(capacity, spec));

                if buf.capacity() < decoded.capacity() || buf.spec() != &spec {
                    *buf = AudioBuffer::<f32>::new(capacity, spec);
                }

                decoded.convert(buf);
                total_frames += buf.frames() as u64;
                encode_planar_block(&mut encoder, buf, channels_raw as usize)?;
            }
            Err(SymphoniaError::DecodeError(_)) => continue,
            Err(err) => return Err(err).context("Failed to decode MP3 frame"),
        }
    }

    let mut writer = encoder
        .finish()
        .context("Failed to finalize OGG Vorbis stream")?;
    writer
        .flush()
        .context("Failed to flush OGG output buffer")?;

    drop(writer);
    temporary.persist_noclobber(output_path)
        .context("Cannot publish output file")?;

    Ok(ConversionStats {
        sample_rate: sample_rate_raw,
        channels: channels_raw,
        total_frames,
    })
}

pub fn convert_folder_mp3_to_ogg(
    input_dir: &Path,
    output_dir: &Path,
    quality: f32,
    recursive: bool,
    on_progress: impl FnMut(BatchProgress) + Send,
) -> Result<BatchSummary> {
    let quality = validate_quality(quality)?;
    let collected = collect_folder_contents(input_dir, recursive)?;

    if collected.files.is_empty() {
        bail!(
            "No MP3 files found in folder: {}",
            input_dir.display()
        );
    }

    fs::create_dir_all(output_dir).with_context(|| {
        format!(
            "Cannot create output folder: {}",
            output_dir.display()
        )
    })?;

    // Recreate the subfolder structure before starting worker threads.
    for rel_subdir in &collected.subdirs {
        let target_subdir = output_dir.join(rel_subdir);
        fs::create_dir_all(&target_subdir).with_context(|| {
            format!(
                "Cannot create output subfolder: {}",
                target_subdir.display()
            )
        })?;
    }

    let total = collected.files.len();
    let worker_count = std::thread::available_parallelism()
        .map(|n| n.get())
        .unwrap_or(1)
        .min(total)
        .max(1);

    let next_idx = AtomicUsize::new(0);
    let completed_count = AtomicUsize::new(0);
    let succeeded_count = AtomicUsize::new(0);
    let failed = Mutex::new(Vec::new());
    let progress_cb = Mutex::new(on_progress);

    std::thread::scope(|scope| {
        for _ in 0..worker_count {
            scope.spawn(|| {
                loop {
                    let idx = next_idx.fetch_add(1, Ordering::Relaxed);
                    if idx >= total {
                        break;
                    }

                    let rel_path = &collected.files[idx];
                    let src_path = input_dir.join(rel_path);
                    let dst_path = output_dir.join(rel_path).with_extension("ogg");

                    match convert_mp3_to_ogg(&src_path, &dst_path, quality) {
                        Ok(_) => {
                            succeeded_count.fetch_add(1, Ordering::Relaxed);
                        }
                        Err(err) => {
                            if let Ok(mut guard) = failed.lock() {
                                guard.push((rel_path.clone(), format!("{err:#}")));
                            }
                        }
                    }

                    if let Ok(mut cb) = progress_cb.lock() {
                        let done = completed_count.fetch_add(1, Ordering::Relaxed) + 1;
                        cb(BatchProgress {
                            completed: done,
                            total,
                            current_file: rel_path.display().to_string(),
                        });
                    }
                }
            });
        }
    });

    let mut failed_list = failed.into_inner().unwrap_or_default();
    failed_list.sort_by(|a, b| a.0.cmp(&b.0));

    Ok(BatchSummary {
        total,
        succeeded: succeeded_count.load(Ordering::Relaxed),
        failed: failed_list,
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::f32::consts::PI;

    #[test]
    fn test_default_output_path() {
        assert_eq!(
            default_output_path(Path::new("muzyka/utwor.mp3")),
            PathBuf::from("muzyka/utwor.ogg")
        );
    }

    #[test]
    fn test_default_output_dir() {
        assert_eq!(
            default_output_dir(Path::new("C:/muzyka/album")),
            PathBuf::from("C:/muzyka/album_ogg")
        );
    }

    #[test]
    fn test_collect_folder_contents_preserves_subdirs_and_respects_recursive_flag() {
        let unique = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap()
            .as_nanos();
        let root = std::env::temp_dir().join(format!("mp3_to_ogg_test_{unique}"));
        let sub = root.join("sub");
        let empty_sub = root.join("empty_sub");
        fs::create_dir_all(&sub).unwrap();
        fs::create_dir_all(&empty_sub).unwrap();

        fs::write(root.join("a.mp3"), b"").unwrap();
        fs::write(root.join("b.MP3"), b"").unwrap();
        fs::write(root.join("ignore.txt"), b"").unwrap();
        fs::write(sub.join("c.mp3"), b"").unwrap();

        let flat = collect_folder_contents(&root, false).unwrap();
        assert_eq!(flat.files.len(), 2);
        assert!(flat.subdirs.is_empty());

        let deep = collect_folder_contents(&root, true).unwrap();
        assert_eq!(deep.files.len(), 3);
        assert_eq!(deep.subdirs.len(), 2);
        assert!(deep.subdirs.contains(&PathBuf::from("empty_sub")));
        assert!(deep.subdirs.contains(&PathBuf::from("sub")));

        let _ = fs::remove_dir_all(&root);
    }

    #[test]
    fn test_validate_quality_bounds() {
        assert!(validate_quality(-0.2).is_ok());
        assert!(validate_quality(0.5).is_ok());
        assert!(validate_quality(1.0).is_ok());
        assert!(validate_quality(-0.3).is_err());
        assert!(validate_quality(1.1).is_err());
        assert!(validate_quality(f32::NAN).is_err());
    }

    #[test]
    fn test_vorbis_encoding_produces_valid_ogg_stream() {
        let sample_rate = NonZeroU32::new(44100).unwrap();
        let channels = NonZeroU8::new(2).unwrap();
        let mut ogg_bytes = Vec::new();

        let mut encoder = VorbisEncoderBuilder::new(sample_rate, channels, &mut ogg_bytes)
            .unwrap()
            .bitrate_management_strategy(VorbisBitrateManagementStrategy::QualityVbr {
                target_quality: 0.4,
            })
            .build()
            .unwrap();

        let num_samples = 22050;
        let left: Vec<f32> = (0..num_samples)
            .map(|i| 0.25 * (2.0 * PI * 440.0 * i as f32 / 44100.0).sin())
            .collect();
        let right = left.clone();

        encoder.encode_audio_block(&[&left, &right]).unwrap();
        encoder.finish().unwrap();

        assert!(
            ogg_bytes.starts_with(b"OggS"),
            "Output should begin with the OggS header"
        );
        assert!(ogg_bytes.len() > 100);
    }
}
