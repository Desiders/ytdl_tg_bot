use crate::{
    entities::{MediaWithFormat, Sections},
    utils::ProcessGroup,
};
use serde::Deserialize;
use std::{
    fmt::Write as _,
    io,
    path::Path,
    process::{Output, Stdio},
    time::Duration,
};
use tokio::{process::Command, time};
use tracing::instrument;
use url::Url;

#[derive(Debug, thiserror::Error)]
pub enum ConvertErrorKind {
    #[error("IO error: {0}")]
    Io(#[from] io::Error),
}

#[derive(Debug, Default, Clone, Copy)]
pub struct ProbedVideo {
    pub width: Option<i64>,
    pub height: Option<i64>,
    pub duration: Option<f32>,
}

#[derive(Deserialize)]
struct FfprobeOutput {
    #[serde(default)]
    streams: Vec<FfprobeStream>,
    #[serde(default)]
    format: FfprobeFormat,
}

#[derive(Deserialize, Default)]
struct FfprobeStream {
    width: Option<i64>,
    height: Option<i64>,
}

#[derive(Deserialize, Default)]
struct FfprobeFormat {
    duration: Option<String>,
}

#[instrument(skip_all)]
pub async fn probe_video(file_path: &Path, executable_path: &str, timeout: u64) -> ProbedVideo {
    let file_path = file_path.to_string_lossy();
    let args = [
        "-v",
        "error",
        "-select_streams",
        "V:0",
        "-show_entries",
        "stream=width,height:format=duration",
        "-of",
        "json",
        &file_path,
    ];
    let Ok(child) = Command::new(executable_path)
        .args(args)
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::null())
        .kill_on_drop(true)
        .process_group(0)
        .spawn()
    else {
        return ProbedVideo::default();
    };
    let _process_group = ProcessGroup::new(&child);
    match time::timeout(Duration::from_secs(timeout), child.wait_with_output()).await {
        Ok(Ok(output)) if output.status.success() => parse_probe(&output.stdout),
        _ => ProbedVideo::default(),
    }
}

fn parse_probe(stdout: &[u8]) -> ProbedVideo {
    let Ok(parsed) = serde_json::from_slice::<FfprobeOutput>(stdout) else {
        return ProbedVideo::default();
    };
    let stream = parsed.streams.into_iter().next().unwrap_or_default();
    ProbedVideo {
        width: stream.width,
        height: stream.height,
        duration: parsed.format.duration.and_then(|duration| duration.parse().ok()),
    }
}

#[instrument(skip_all)]
pub async fn download_and_convert(url: &str, output_file_path: &Path, executable_path: &str, timeout: u64) -> Result<(), ConvertErrorKind> {
    let output_file_path = output_file_path.to_string_lossy();
    let args = ["-y", "-hide_banner", "-loglevel", "error", "-i", url, &output_file_path];
    run_ffmpeg(&args, executable_path, timeout).await
}

#[instrument(skip_all)]
pub async fn remux_copy(url: &str, output_file_path: &Path, executable_path: &str, timeout: u64) -> Result<(), ConvertErrorKind> {
    let output_file_path = output_file_path.to_string_lossy();
    let args = [
        "-y",
        "-hide_banner",
        "-loglevel",
        "error",
        "-i",
        url,
        "-map_metadata",
        "0",
        "-c",
        "copy",
        "-movflags",
        "+faststart",
        &output_file_path,
    ];
    run_ffmpeg(&args, executable_path, timeout).await
}

#[instrument(skip_all)]
pub async fn render_slideshow(
    format: &MediaWithFormat,
    audio: &Url,
    section: Option<&Sections>,
    output_file_path: &Path,
    executable_path: &str,
    timeout: u64,
) -> Result<(), ConvertErrorKind> {
    let images = &format.slideshow_images;
    let count = images.len();
    let (Some(width), Some(height), Some(duration)) = (format.width, format.height, format.duration) else {
        return Err(io::Error::other("Missing slideshow dimensions or duration").into());
    };
    if width <= 0 || height <= 0 || !duration.is_finite() || duration <= 0.0 {
        return Err(io::Error::other("Invalid slideshow dimensions or duration").into());
    }
    let mut args = vec![
        "-y",
        "-hide_banner",
        "-loglevel",
        "error",
        "-xerror",
        "-filter_complex_threads",
        "2",
    ];
    for url in images.iter().chain([audio]) {
        args.extend([
            "-protocol_whitelist",
            "http,https,tcp,tls,httpproxy",
            "-threads",
            "1",
            "-i",
            url.as_str(),
        ]);
    }

    // Scale and blur each still once, before duplicating frames for playback.
    let mut filters = String::new();
    for i in 0..count {
        let _ = write!(
            filters,
            "[{i}:v:0]trim=end_frame=1,split[a{i}][b{i}];\
             [a{i}]scale=270:480:force_original_aspect_ratio=increase,crop=270:480,gblur=sigma=15,\
             eq=brightness=-0.16:saturation=0.75,scale={width}:{height}:out_range=tv,setsar=1[bg{i}];\
             [b{i}]scale={width}:{height}:force_original_aspect_ratio=decrease:force_divisible_by=2:flags=lanczos:out_range=tv,\
             setsar=1[fg{i}];\
             [bg{i}][fg{i}]overlay=(W-w)/2:(H-h)/2:shortest=1,setsar=1,format=yuv420p[s{i}];"
        );
    }
    for i in 0..count {
        let _ = write!(filters, "[s{i}]");
    }
    // An extra timestamp at the end of the soundtrack holds the last slide for its full interval.
    let _ = write!(
        filters,
        "concat=n={count}:v=1:a=0,tpad=stop_mode=clone:stop=1,settb=AVTB,\
         setpts=N*{duration}/({count}*TB),fps='max(30,ceil({count}/{duration}))'[v]"
    );

    let audio_stream = format!("{count}:a:0");
    let start = section.and_then(|section| section.start).unwrap_or_default().to_string();
    let end = section
        .and_then(|section| section.end)
        .map_or(f64::from(duration), |end| f64::from(end).min(f64::from(duration)))
        .to_string();
    let output_file_path = output_file_path.to_string_lossy();
    args.extend([
        "-filter_complex",
        &filters,
        "-map",
        "[v]",
        "-map",
        &audio_stream,
        "-ss",
        &start,
        "-to",
        &end,
    ]);
    // Let x264 place keyframes at slide changes without forcing one every two seconds.
    args.extend(["-c:v", "libx264", "-preset", "veryfast", "-crf", "18", "-threads", "4", "-g", "300"]);
    args.extend(["-c:a", "aac", "-movflags", "+faststart", "-f", "mp4", &output_file_path]);
    run_ffmpeg(&args, executable_path, timeout).await
}

#[instrument(skip_all)]
pub async fn extract_audio(
    url: &str,
    section: Option<&Sections>,
    output_file_path: &Path,
    executable_path: &str,
    timeout: u64,
) -> Result<(), ConvertErrorKind> {
    let output_file_path = output_file_path.to_string_lossy();
    let mut args = vec!["-y", "-hide_banner", "-loglevel", "error", "-i", url, "-vn", "-map_metadata", "0"];
    let start = section.and_then(|section| section.start).map(|start| start.to_string());
    let end = section.and_then(|section| section.end).map(|end| end.to_string());
    if let Some(start) = start.as_deref() {
        args.extend(["-ss", start]);
    }
    if let Some(end) = end.as_deref() {
        args.extend(["-to", end]);
    }
    let mut copy_args = args.clone();
    copy_args.extend(["-c:a", "copy", "-movflags", "+faststart", &output_file_path]);
    if run_ffmpeg(&copy_args, executable_path, timeout).await.is_ok() {
        return Ok(());
    }
    args.extend(["-c:a", "aac", "-movflags", "+faststart", &output_file_path]);
    run_ffmpeg(&args, executable_path, timeout).await
}

async fn run_ffmpeg(args: &[&str], executable_path: &str, timeout: u64) -> Result<(), ConvertErrorKind> {
    let child = Command::new(executable_path)
        .args(args)
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::piped())
        .kill_on_drop(true)
        .process_group(0)
        .spawn()?;
    let _process_group = ProcessGroup::new(&child);

    match time::timeout(Duration::from_secs(timeout), child.wait_with_output()).await {
        Ok(Ok(Output { status, stderr, .. })) => {
            let stderr = String::from_utf8_lossy(&stderr);
            if status.success() {
                Ok(())
            } else {
                match status.code() {
                    Some(code) => Err(io::Error::other(format!("Ffmpeg exited with code {code} and message: {stderr}")).into()),
                    None => Err(io::Error::other(format!("Ffmpeg exited with and message: {stderr}")).into()),
                }
            }
        }
        Ok(Err(err)) => Err(err.into()),
        Err(_) => Err(io::Error::new(io::ErrorKind::TimedOut, "Ffmpeg timed out").into()),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use tempfile::tempdir;

    #[tokio::test]
    async fn direct_video_and_audio_keep_the_source_creation_time() {
        let dir = tempdir().unwrap();
        let source = dir.path().join("source.mp4");
        let video = dir.path().join("video.mp4");
        let audio = dir.path().join("audio.m4a");
        let ffmpeg = "/usr/bin/ffmpeg";
        run_ffmpeg(
            &[
                "-v",
                "error",
                "-f",
                "lavfi",
                "-i",
                "color=size=16x16:rate=1",
                "-f",
                "lavfi",
                "-i",
                "anullsrc",
                "-t",
                "1",
                "-c:v",
                "mpeg4",
                "-metadata",
                "creation_time=2020-03-04T05:06:07Z",
                source.to_str().unwrap(),
            ],
            ffmpeg,
            10,
        )
        .await
        .unwrap();
        remux_copy(source.to_str().unwrap(), &video, ffmpeg, 10).await.unwrap();
        extract_audio(source.to_str().unwrap(), None, &audio, ffmpeg, 10).await.unwrap();
        for path in [video, audio] {
            let probe = Command::new("/usr/bin/ffprobe")
                .args(["-v", "error", "-show_entries", "format_tags=creation_time"])
                .arg(path)
                .output()
                .await
                .unwrap();
            assert!(probe.status.success());
            assert!(String::from_utf8_lossy(&probe.stdout).contains("creation_time=2020-03-04T05:06:07"));
        }
    }
}
