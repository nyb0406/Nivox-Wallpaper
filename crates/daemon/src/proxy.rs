use std::{
    fs::{self, OpenOptions},
    os::windows::{ffi::OsStrExt, process::CommandExt},
    path::{Path, PathBuf},
    process::{Command, Stdio},
    sync::{
        Arc,
        atomic::{AtomicBool, Ordering},
    },
    time::{Duration, Instant, SystemTime, UNIX_EPOCH},
};

use anyhow::{Context, Result, bail};
use windows::{
    Win32::{Media::MediaFoundation::*, System::Com::StructuredStorage::PROPVARIANT},
    core::{BOOL, GUID, Interface, PCWSTR},
};

use crate::video::{self, MediaRuntime};

const MIN_CACHE_BYTES: u64 = 1_024;
const NO_EVENTS_AVAILABLE: i32 = 0xC00D_3E80u32 as i32;

#[derive(Clone, Debug)]
pub(crate) struct Job {
    pub wallpaper_id: String,
    pub source: PathBuf,
    pub cache: PathBuf,
    pub width: u32,
    pub height: u32,
    pub fps: f32,
    pub cancelled: Arc<AtomicBool>,
}

pub(crate) struct Plan {
    pub playback_path: PathBuf,
    pub job: Option<Job>,
}

pub(crate) fn fit_bounds(width: u32, height: u32, max_w: u32, max_h: u32) -> (u32, u32) {
    let scale = (max_w as f64 / width.max(1) as f64)
        .min(max_h as f64 / height.max(1) as f64)
        .min(1.0);
    (
        ((width as f64 * scale).floor() as u32) & !1,
        ((height as f64 * scale).floor() as u32) & !1,
    )
}

pub(crate) fn plan(
    wallpaper_id: &str,
    source: &Path,
    source_width: u32,
    source_height: u32,
    target_width: u32,
    target_height: u32,
    fps: Option<f32>,
) -> Option<Plan> {
    let (cache, width, height) = nivox_shared::playback_cache::proxy_path(
        source,
        [source_width, source_height],
        [target_width, target_height],
    )?;
    let fps = fps
        .filter(|rate| rate.is_finite())
        .unwrap_or(30.0)
        .clamp(1.0, 30.0);
    let job = Job {
        wallpaper_id: wallpaper_id.to_owned(),
        source: source.to_owned(),
        cache: cache.clone(),
        width,
        height,
        fps,
        cancelled: Arc::new(AtomicBool::new(false)),
    };
    let ready = fs::metadata(&cache)
        .is_ok_and(|metadata| metadata.is_file() && metadata.len() > MIN_CACHE_BYTES);
    Some(Plan {
        playback_path: if ready { cache } else { source.to_owned() },
        job: (!ready).then_some(job),
    })
}

pub(crate) fn build(job: &Job) -> Result<bool> {
    if job.cancelled.load(Ordering::Acquire) {
        return Ok(false);
    }
    if fs::metadata(&job.cache)
        .is_ok_and(|metadata| metadata.is_file() && metadata.len() > MIN_CACHE_BYTES)
    {
        return Ok(true);
    }
    let _runtime = MediaRuntime::start().context("Initialize Media Foundation proxy worker")?;
    let directory = job
        .cache
        .parent()
        .context("Proxy cache has no parent directory")?;
    fs::create_dir_all(directory)?;
    let nonce = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap_or_default()
        .as_nanos();
    let stem = job
        .cache
        .file_stem()
        .and_then(|value| value.to_str())
        .context("Proxy cache name is not valid Unicode")?;
    let temporary = directory.join(format!("{stem}.partial-{}-{nonce}.mp4", std::process::id()));

    let result = (|| -> Result<bool> {
        let mf_result = encode(job, &temporary, &job.cancelled)
            .and_then(|()| verify_temporary_proxy(&temporary, (job.width, job.height)));
        if let Err(mf_err) = mf_result {
            let _ = fs::remove_file(&temporary);
            if job.cancelled.load(Ordering::Acquire) {
                return Ok(false);
            }
            if let Some(ffmpeg) = find_ffmpeg() {
                encode_with_ffmpeg(&ffmpeg, job, &temporary).with_context(|| {
                    format!("Media Foundation failed ({mf_err:#}); ffmpeg fallback also failed")
                })?;
                verify_temporary_proxy(&temporary, (job.width, job.height))?;
            } else {
                return Err(mf_err);
            }
        }
        finalize_temporary_proxy(&temporary, &job.cache, &job.cancelled)
    })();

    if !matches!(result, Ok(true)) {
        let _ = fs::remove_file(&temporary);
    }
    result
}

fn finalize_temporary_proxy(
    temporary: &Path,
    cache: &Path,
    cancelled: &AtomicBool,
) -> Result<bool> {
    if cancelled.load(Ordering::Acquire) {
        let _ = fs::remove_file(temporary);
        return Ok(false);
    }
    if cache.exists() {
        fs::remove_file(cache).context("Remove an incomplete cached proxy")?;
    }
    if cancelled.load(Ordering::Acquire) {
        let _ = fs::remove_file(temporary);
        return Ok(false);
    }
    fs::rename(temporary, cache).context("Install the verified playback proxy")?;
    Ok(true)
}

fn verify_temporary_proxy(temporary: &Path, expected: (u32, u32)) -> Result<()> {
    let size = fs::metadata(temporary)
        .context("Proxy encoder did not produce a file")?
        .len();
    if size <= MIN_CACHE_BYTES {
        bail!("Proxy encoder produced an empty file.");
    }
    OpenOptions::new()
        .write(true)
        .open(temporary)
        .context("Open the encoded proxy for flushing")?
        .sync_all()
        .context("Flush the encoded proxy")?;
    video::validate_proxy_with_runtime(temporary, expected)
}

fn find_ffmpeg() -> Option<PathBuf> {
    let paths = std::env::var_os("PATH")?;
    for dir in std::env::split_paths(&paths) {
        let candidate = dir.join("ffmpeg.exe");
        if let Ok(valid) = nivox_shared::validate_local_file(&candidate, None) {
            return Some(valid);
        }
    }
    None
}

fn encode_with_ffmpeg(ffmpeg: &Path, job: &Job, output: &Path) -> Result<()> {
    const CREATE_NO_WINDOW: u32 = 0x0800_0000;
    let source = nivox_shared::validate_local_file(&job.source, None)?;
    let vf = format!(
        "scale={}:{}:flags=bilinear,format=yuv420p",
        job.width, job.height
    );
    let fps = format!("{:.3}", job.fps);
    let output_result = Command::new(ffmpeg)
        .args(["-y", "-hide_banner", "-loglevel", "error", "-i"])
        .arg(&source)
        .args([
            "-map",
            "0:v:0",
            "-map",
            "0:a:0?",
            "-vf",
            &vf,
            "-r",
            &fps,
            "-c:v",
            "libx264",
            "-profile:v",
            "main",
            "-pix_fmt",
            "yuv420p",
            "-preset",
            "veryfast",
            "-crf",
            "21",
            "-c:a",
            "aac",
            "-b:a",
            "192k",
            "-ac",
            "2",
            "-movflags",
            "+faststart",
            "-f",
            "mp4",
        ])
        .arg(output)
        .creation_flags(CREATE_NO_WINDOW)
        .stdin(Stdio::null())
        .output()
        .context("Launch ffmpeg.exe fallback")?;
    if !output_result.status.success() {
        let stderr = String::from_utf8_lossy(&output_result.stderr);
        let msg = stderr.trim();
        if msg.is_empty() {
            bail!("ffmpeg.exe exited with {}", output_result.status);
        }
        bail!("{msg}");
    }
    Ok(())
}

unsafe fn has_audio_stream(source: &IMFMediaSource) -> bool {
    // SAFETY: Caller passes a valid IMFMediaSource from this worker thread.
    let Ok(pd) = (unsafe { source.CreatePresentationDescriptor() }) else {
        return false;
    };
    let Ok(count) = (unsafe { pd.GetStreamDescriptorCount() }) else {
        return false;
    };
    for index in 0..count {
        let mut selected = BOOL::default();
        let mut sd = None;
        if unsafe { pd.GetStreamDescriptorByIndex(index, &mut selected, &mut sd) }.is_err() {
            continue;
        }
        if !selected.as_bool() {
            continue;
        }
        let Some(sd) = sd else {
            continue;
        };
        let Ok(handler) = (unsafe { sd.GetMediaTypeHandler() }) else {
            continue;
        };
        if unsafe { handler.GetMajorType() }.is_ok_and(|major| major == MFMediaType_Audio) {
            return true;
        }
    }
    false
}

fn encode(job: &Job, output: &Path, cancelled: &AtomicBool) -> Result<()> {
    let source_url = video::file_url(&job.source)?;
    let output_wide: Vec<u16> = output.as_os_str().encode_wide().chain([0]).collect();

    // SAFETY: COM/MF and null-terminated paths stay live on this worker for each call.
    unsafe {
        let resolver = MFCreateSourceResolver()?;
        let mut object_type = MF_OBJECT_INVALID;
        let mut object = None;
        resolver.CreateObjectFromURL(
            &source_url,
            MF_RESOLUTION_MEDIASOURCE.0 as u32,
            None,
            &mut object_type,
            &mut object,
        )?;
        let source: IMFMediaSource = object
            .context("Media Foundation did not return a media source")?
            .cast()?;

        let profile = MFCreateTranscodeProfile()?;
        let mut video_attributes = None;
        MFCreateAttributes(&mut video_attributes, 8)?;
        let video_attributes = video_attributes.context("Create H.264 profile attributes")?;
        video_attributes.SetGUID(&MF_MT_SUBTYPE, &MFVideoFormat_H264)?;
        video_attributes.SetUINT32(&MF_MT_MPEG2_PROFILE, eAVEncH264VProfile_Main.0 as u32)?;
        video_attributes.SetUINT64(
            &MF_MT_FRAME_SIZE,
            (u64::from(job.width) << 32) | u64::from(job.height),
        )?;
        let frame_rate_num = (job.fps * 1_000.0).round() as u32;
        video_attributes.SetUINT64(&MF_MT_FRAME_RATE, (u64::from(frame_rate_num) << 32) | 1_000)?;
        video_attributes.SetUINT64(&MF_MT_PIXEL_ASPECT_RATIO, (1u64 << 32) | 1)?;
        video_attributes.SetUINT32(&MF_MT_INTERLACE_MODE, MFVideoInterlace_Progressive.0 as u32)?;
        let pixels = u64::from(job.width) * u64::from(job.height);
        let bitrate = if pixels <= 1280 * 720 && job.fps < 50.0 {
            4_000_000
        } else if job.fps >= 50.0 || pixels > 1920 * 1080 {
            8_000_000
        } else {
            6_000_000
        };
        video_attributes.SetUINT32(&MF_MT_AVG_BITRATE, bitrate)?;
        profile.SetVideoAttributes(&video_attributes)?;

        if has_audio_stream(&source) {
            let mut audio_attributes = None;
            MFCreateAttributes(&mut audio_attributes, 7)?;
            let audio_attributes = audio_attributes.context("Create AAC profile attributes")?;
            audio_attributes.SetGUID(&MF_MT_SUBTYPE, &MFAudioFormat_AAC)?;
            audio_attributes.SetUINT32(&MF_MT_AUDIO_BITS_PER_SAMPLE, 16)?;
            audio_attributes.SetUINT32(&MF_MT_AUDIO_SAMPLES_PER_SECOND, 48_000)?;
            audio_attributes.SetUINT32(&MF_MT_AUDIO_NUM_CHANNELS, 2)?;
            audio_attributes.SetUINT32(&MF_MT_AUDIO_AVG_BYTES_PER_SECOND, 24_000)?;
            audio_attributes.SetUINT32(&MF_MT_AUDIO_BLOCK_ALIGNMENT, 1)?;
            audio_attributes.SetUINT32(&MF_MT_AAC_AUDIO_PROFILE_LEVEL_INDICATION, 0x29)?;
            profile.SetAudioAttributes(&audio_attributes)?;
        }

        let mut container_attributes = None;
        MFCreateAttributes(&mut container_attributes, 2)?;
        let container_attributes =
            container_attributes.context("Create MP4 container attributes")?;
        container_attributes
            .SetGUID(&MF_TRANSCODE_CONTAINERTYPE, &MFTranscodeContainerType_MPEG4)?;
        container_attributes.SetUINT32(
            &MF_TRANSCODE_TOPOLOGYMODE,
            MF_TRANSCODE_TOPOLOGYMODE_HARDWARE_ALLOWED.0 as u32,
        )?;
        profile.SetContainerAttributes(&container_attributes)?;

        let topology = MFCreateTranscodeTopology(&source, PCWSTR(output_wide.as_ptr()), &profile)
            .context("Build the Media Foundation transcode topology")?;
        let session = MFCreateMediaSession(None)?;
        session.SetTopology(0, &topology)?;
        let start_position: PROPVARIANT = std::mem::zeroed();
        session.Start(&GUID::zeroed(), &start_position)?;

        let transcode_result = wait_for_encoding(&session, cancelled);
        let _ = session.Close();
        let _ = session.Shutdown();
        let _ = source.Shutdown();
        transcode_result
    }
}

fn wait_for_encoding(session: &IMFMediaSession, cancelled: &AtomicBool) -> Result<()> {
    let deadline = Instant::now() + Duration::from_secs(60 * 60);
    let mut ended = false;
    loop {
        if cancelled.load(Ordering::Acquire) {
            // SAFETY: Close the active session immediately when wallpaper removal cancels the job.
            let _ = unsafe { session.Close() };
            bail!("Proxy encoding cancelled");
        }
        if Instant::now() >= deadline {
            bail!("Timed out while Media Foundation was building the playback proxy.");
        }
        // SAFETY: The session is live; NO_WAIT only polls its event queue.
        let event = match unsafe { session.GetEvent(MF_EVENT_FLAG_NO_WAIT) } {
            Ok(event) => event,
            Err(error) if error.code().0 == NO_EVENTS_AVAILABLE => {
                std::thread::sleep(Duration::from_millis(50));
                continue;
            }
            Err(error) => return Err(error.into()),
        };
        // SAFETY: The event's COM reference stays alive while reading its fields.
        let event_type = unsafe { event.GetType()? };
        let status = unsafe { event.GetStatus()? };
        status
            .ok()
            .context("Media Foundation reported an encoding failure")?;

        if event_type == MEError.0 as u32 {
            bail!("Media Foundation reported an encoding error.");
        }
        if event_type == MESessionEnded.0 as u32 {
            ended = true;
            // SAFETY: The session ended before Close.
            unsafe { session.Close()? };
        } else if event_type == MESessionClosed.0 as u32 {
            if ended {
                return Ok(());
            }
            bail!("Media Foundation closed the transcode session before encoding finished.");
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn cancel_before_rename_aborts_install_and_removes_temporary() {
        let tmp = tempfile::tempdir().unwrap();
        let temp_file = tmp.path().join("abc.partial-1-2.mp4");
        let cache_file = tmp.path().join("abc-1920x1080.mp4");
        fs::write(&temp_file, vec![1u8; 2048]).unwrap();

        let cancelled = AtomicBool::new(true);
        let installed = finalize_temporary_proxy(&temp_file, &cache_file, &cancelled).unwrap();
        assert!(!installed);
        assert!(!temp_file.exists());
        assert!(!cache_file.exists());

        // When not cancelled, atomic rename promotes the file cleanly.
        fs::write(&temp_file, vec![2u8; 2048]).unwrap();
        let active = AtomicBool::new(false);
        let installed = finalize_temporary_proxy(&temp_file, &cache_file, &active).unwrap();
        assert!(installed);
        assert!(!temp_file.exists());
        assert!(cache_file.is_file());
    }
}
