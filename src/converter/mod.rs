use std::collections::HashMap;
use std::sync::Arc;

use anyhow::anyhow;
use format::{Conversion, ConverterFormat};
use job::{Job, ProgressUpdate};
use log::error;
use log::info;
use speed::ConversionSpeed;
use tokio::fs;
use tokio::io::AsyncBufReadExt as _;
use tokio::io::BufReader;
use tokio::process::Command;
use tokio::sync::mpsc;

pub mod format;
pub mod gpu;
pub mod job;
pub mod speed;

/// Scans /dev/dri/ for the lowest-numbered renderD* device; falls back to renderD128.
async fn find_vaapi_device() -> String {
    if let Ok(mut entries) = fs::read_dir("/dev/dri").await {
        let mut render_devices: Vec<String> = Vec::new();
        while let Ok(Some(entry)) = entries.next_entry().await {
            let name = entry.file_name().to_string_lossy().into_owned();
            if name.starts_with("renderD") {
                render_devices.push(entry.path().to_string_lossy().into_owned());
            }
        }
        // Sort so renderD128 comes before renderD129, etc.
        render_devices.sort();
        if let Some(device) = render_devices.into_iter().next() {
            return device;
        }
    }
    "/dev/dri/renderD128".to_string()
}

pub struct Converter {
    pub conversion: Conversion,
    speed: ConversionSpeed,
    keep_metadata: bool,
}

impl Converter {
    pub fn new(
        from: ConverterFormat,
        to: ConverterFormat,
        speed: ConversionSpeed,
        keep_metadata: bool,
    ) -> Self {
        Self {
            conversion: Conversion::new(from, to),
            speed,
            keep_metadata,
        }
    }

    pub async fn convert(
        &self,
        job: &mut Job,
        gpu: &gpu::ConverterGPU,
        vaapi_device_path: Option<&str>,
    ) -> anyhow::Result<(mpsc::Receiver<ProgressUpdate>, tokio::process::Child)> {
        let (tx, rx) = mpsc::channel(1);
        let input_filename = format!("input/{}.{}", job.id, self.conversion.from.to_string());
        let output_filename = format!("output/{}.{}", job.id, self.conversion.to.to_string());
        // let gpu = gpu::get_gpu().await;
        // let bitrate = job.bitrate().await?;
        // let fps = job.fps().await?;
        // the above but we run in parallel
        let (bitrate, fps) = job.bitrate_and_fps().await?;
        let args = self
            .conversion
            .to_args(&self.speed, gpu, bitrate, fps, job)
            .await?;

        // Detect whether to_args selected a vaapi encoder (e.g. "h264_vaapi")
        let uses_vaapi = args
            .windows(2)
            .any(|w| w[0] == "-c:v" && w[1].contains("vaapi"));

        let metadata_args: Vec<String> = if self.keep_metadata {
            vec![
                "-map_metadata".into(), "0".into(),
                "-map_chapters".into(), "0".into(),
            ]
        } else {
            vec![
                "-map_metadata".into(), "-1".into(),
                "-map_chapters".into(), "-1".into(),
            ]
        };

        let base: Vec<String> = vec![
            "-hide_banner".into(),
            "-loglevel".into(),
            "error".into(),
            "-progress".into(),
            "pipe:1".into(),
        ];

        let command: Vec<String> = if uses_vaapi {
            // Software decode → CPU frames → hwupload → GPU vaapi frames → encode.
            // Unlike -hwaccel vaapi, this works for any input format because it
            // does not require a vaapi-capable decoder for the input container.
            let device = vaapi_device_path
                .map(|s| s.to_string())
                .unwrap_or(find_vaapi_device().await);
            // Merge hwupload,scale_vaapi into any -vf already present in args (e.g.
            // the scale=160:-1 added for very narrow inputs), so we don't emit two
            // conflicting -vf options.
            let upload_chain = "hwupload,scale_vaapi=format=nv12";
            let mut encoding_args = args.clone();
            if let Some(pos) = encoding_args.iter().position(|a| a == "-vf") {
                let existing = encoding_args[pos + 1].clone();
                encoding_args[pos + 1] = format!("{},{}", existing, upload_chain);
            } else {
                encoding_args.extend(["-vf".into(), upload_chain.into()]);
            }
            [
                base,
                vec![
                    "-init_hw_device".into(),
                    format!("vaapi=hwdevice:{}", device),
                    "-filter_hw_device".into(),
                    "hwdevice".into(),
                    "-i".into(),
                    input_filename.clone(),
                ],
                encoding_args,
                metadata_args,
                vec![output_filename.clone()],
            ]
            .concat()
        } else {
            // Non-vaapi encoders (nvenc/cuda, qsv, software): delegate hwaccel
            // argument generation to gpu.hwaccel_args() as before.
            [
                base,
                gpu.hwaccel_args(vaapi_device_path),
                vec!["-i".into(), input_filename.clone()],
                args,
                metadata_args,
                vec![output_filename.clone()],
            ]
            .concat()
        };

        info!("running 'ffmpeg {}'", command.join(" "));

        let mut process = Command::new("ffmpeg")
            .args(command)
            .stdin(std::process::Stdio::null())
            .stdout(std::process::Stdio::piped())
            .stderr(std::process::Stdio::piped())
            .spawn()
            .map_err(|e| anyhow!("failed to spawn ffmpeg: {}", e))?;

        let stderr = process
            .stderr
            .take()
            .ok_or_else(|| anyhow!("failed to take stderr"))?;

        let tx_arc = Arc::new(tx);

        let tx = Arc::clone(&tx_arc);

        tokio::spawn(async move {
            let mut lines = BufReader::new(stderr).lines();
            while let Ok(Some(line)) = lines.next_line().await {
                error!("{}", line);
                tx.send(ProgressUpdate::Error(line)).await.unwrap();
            }
        });

        let stdout = process
            .stdout
            .take()
            .ok_or_else(|| anyhow!("failed to take stdout"))?;
        let reader = BufReader::new(stdout);

        let tx = Arc::clone(&tx_arc);

        tokio::spawn(async move {
            let mut lines = reader.lines();
            while let Ok(Some(out)) = lines.next_line().await {
                let mut map = HashMap::new();
                for line in out.split("\n") {
                    if let Some((k, v)) = line.split_once("=") {
                        map.insert(k.trim(), v.trim());
                    }
                }

                let mut reports = Vec::new();

                if let Some(frame) = map.get("frame").and_then(|s| s.parse().ok()) {
                    reports.push(ProgressUpdate::Frame(frame));
                }

                if let Some(fps) = map.get("fps").and_then(|s| s.parse().ok()) {
                    reports.push(ProgressUpdate::FPS(fps));
                }

                for report in reports {
                    if tx.send(report).await.is_err() {
                        break;
                    }
                }
            }
        });

        Ok((rx, process))
    }
}
