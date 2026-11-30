use crate::config::Config;
use crate::encode::{self, Stream};
use crate::scan;
use std::fs;
use std::path::Path;

pub fn show(file: &Path, cfg: &Config) -> crate::Result<()> {
    let file = std::path::absolute(file)?;
    let metadata = fs::symlink_metadata(&file).map_err(|e| format!("can't read {}: {e}", file.display()))?;
    if !metadata.is_file() {
        return Err(format!("{} is not a regular file", file.display()).into());
    }
    let folder = fs::canonicalize(file.parent().unwrap())?;
    let watches = cfg.watches();
    let mut matching = watches.iter().filter(|w| fs::canonicalize(&w.dir).is_ok_and(|p| p == folder));
    let watch = matching.next();
    if matching.next().is_some() {
        return Err(format!("{} matches more than one configured watch folder", folder.display()).into());
    }
    let in_watch = watch.is_some();
    let watch = watch.unwrap_or(&watches[0]);
    let profile = cfg.profile(&watch.profile)?;
    let output = encode::output_path(cfg, &file, &watch.output, &watch.profile);
    println!("Input: {}", file.display());
    if !in_watch {
        println!("Outside the watched folders. Showing the plan if placed in {}.", watch.dir.display());
    }
    println!("Watch folder: {}", watch.dir.display());
    println!("Profile: {}", watch.profile);
    println!("Planned output: {}", output.display());

    if let Some(reason) = scan::exclusion(&file, Some(&cfg.extensions), &cfg.ignore) {
        println!("Action: ignore ({reason})\nOriginal: leave in place");
        return Ok(());
    }
    if watch.dir.join(scan::PROCESSING).join(file.file_name().unwrap()).try_exists()? {
        println!("Action: wait (another input with this name is queued)\nOriginal: leave in place");
        return Ok(());
    }
    if output.try_exists()? {
        println!("Action: wait (output already exists)\nOriginal: leave in place");
        return Ok(());
    }

    let media = encode::probe(&cfg.ffprobe, &file, profile.ignore_errors)?;
    if let Some(codec) = media.skipped_codec(profile) {
        println!("Action: skip encoding (already {codec})");
        println!("Original: archive in {}", watch.done.display());
        return Ok(());
    }

    println!("Action: encode");
    let args = media.output_args(profile);
    if !profile.input_args.is_empty() {
        println!("FFmpeg input args: {:?}", profile.input_args);
    }
    println!("FFmpeg output args: {args:?}");
    if let Some(mapped) = stream_plan(&profile.input_args, &args, &media.streams) {
        println!("Streams:");
        for (index, (stream, codec)) in mapped.iter().enumerate() {
            let action = match codec {
                Some("copy") => "copy".into(),
                Some(name) => format!("encode with {name}"),
                None => "use FFmpeg's default codec".into(),
            };
            println!("  {} -> output #{index}: {action}", stream_label(stream));
        }
        for stream in &media.streams {
            if !mapped.iter().any(|(mapped, _)| mapped.index == stream.index) {
                println!("  {}: omitted", stream_label(stream));
            }
        }
    } else {
        println!("Input streams (FFmpeg resolves this profile's stream mapping and codec choices):");
        for stream in &media.streams {
            println!("  {}", stream_label(stream));
        }
    }
    if let Some(min) = profile.min_vmaf {
        println!("Quality gate: minimum VMAF {min}");
    }
    if cfg.delete_source && profile.preserve_duration && media.has_verifiable_durations() {
        println!(
            "Original on success: delete only if durations and stream counts are verified, otherwise archive in {}",
            watch.done.display()
        );
    } else {
        println!("Original on success: archive in {}", watch.done.display());
    }
    println!("Original on media failure: move to {}", watch.failed.display());
    Ok(())
}

fn stream_label(stream: &Stream) -> String {
    let kind = if stream.is_attached_picture() { "attached picture" } else { &stream.codec_type };
    format!("input #{} {kind} ({})", stream.index, stream.codec_name.as_deref().unwrap_or("unknown codec"))
}

// Resolve explicit maps from the single source and the codec options used by ordinary profiles.
// Leave automatic selection, filter graph outputs and other FFmpeg syntax to FFmpeg.
fn stream_plan<'a>(
    input_args: &[String],
    args: &'a [String],
    streams: &'a [Stream],
) -> Option<Vec<(&'a Stream, Option<&'a str>)>> {
    if !input_args.chunks(2).all(|pair| {
        matches!(pair, [option, _] if matches!(option.as_str(), "-hwaccel" | "-hwaccel_device" | "-hwaccel_output_format" | "-ss" | "-threads"))
    }) {
        return None;
    }
    let mut mapped = Vec::new();
    let mut codec_options = Vec::new();
    for pair in args.chunks(2) {
        let [option, value] = pair else { return None };
        let (name, spec) = option.split_once(':').unwrap_or((option, ""));
        match name {
            "-map" => {
                let (map, optional) = value.strip_suffix('?').map_or((value.as_str(), false), |s| (s, true));
                let (map, remove) = map.strip_prefix('-').map_or((map, false), |s| (s, true));
                let spec = if map == "0" { "" } else { map.strip_prefix("0:")? };
                let positions = select(spec, streams.iter().enumerate(), false)?;
                if remove {
                    let before = mapped.len();
                    mapped.retain(|position| !positions.contains(position));
                    if mapped.len() == before && !optional {
                        return None;
                    }
                } else if positions.is_empty() && !optional {
                    return None;
                } else {
                    mapped.extend(positions);
                }
            }
            "-c" | "-codec" => codec_options.push((spec, value.as_str())),
            "-vcodec" => codec_options.push(("v", value.as_str())),
            "-acodec" => codec_options.push(("a", value.as_str())),
            "-scodec" => codec_options.push(("s", value.as_str())),
            "-b" | "-crf" | "-preset" | "-tune" | "-cq" | "-rc" | "-movflags" | "-q" | "-qscale"
            | "-pix_fmt" | "-profile" | "-level" | "-threads" | "-vf" | "-af" | "-t" => {}
            _ => return None,
        }
    }
    if mapped.is_empty() {
        return None;
    }
    let mut result: Vec<_> = mapped.into_iter().map(|position| (&streams[position], None)).collect();
    for (spec, codec) in codec_options {
        let positions = select(spec, result.iter().map(|(stream, _)| *stream).enumerate(), true)?;
        for position in positions {
            result[position].1 = Some(codec);
        }
    }
    Some(result)
}

fn select<'a>(
    spec: &str,
    streams: impl Iterator<Item = (usize, &'a Stream)>,
    output: bool,
) -> Option<Vec<usize>> {
    if spec.is_empty() {
        return Some(streams.map(|(position, _)| position).collect());
    }
    if let Ok(index) = spec.parse::<usize>() {
        return Some(
            streams
                .filter_map(|(position, stream)| {
                    (index == if output { position } else { stream.index }).then_some(position)
                })
                .collect(),
        );
    }
    let (kind, nth) = match spec.split_once(':') {
        Some((kind, index)) => (kind, Some(index.parse::<usize>().ok()?)),
        None => (spec, None),
    };
    let codec_type = match kind {
        "v" | "V" => "video",
        "a" => "audio",
        "s" => "subtitle",
        "t" => "attachment",
        "d" => "data",
        _ => return None,
    };
    let mut positions = streams.filter_map(|(position, stream)| {
        (stream.codec_type == codec_type && (kind != "V" || !stream.is_attached_picture()))
            .then_some(position)
    });
    Some(match nth {
        Some(index) => positions.nth(index).into_iter().collect(),
        None => positions.collect(),
    })
}
