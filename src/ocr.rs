// 0BSD — see LICENSE.
//! Native OCR. On macOS the daemon asks a persistent helper subprocess (this
//! binary with the hidden `__ocr` command) to run the system Vision framework
//! (`VNRecognizeTextRequest`). Keeping Vision in a child process means a hung
//! system service can be killed and never wedges the daemon; other platforms
//! report `input_unavailable`.

use crate::api::{ApiError, ErrorCode, OcrOut};

/// Recognition level: accurate (default) or fast. `desktop_observe
/// { ocr_level }` accepts these names.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum OcrLevel {
    Accurate,
    Fast,
}

impl OcrLevel {
    pub fn parse(value: Option<&str>) -> Result<Self, ApiError> {
        match value {
            None | Some("accurate") => Ok(Self::Accurate),
            Some("fast") => Ok(Self::Fast),
            Some(other) => Err(ApiError::bad_request(format!(
                "unsupported ocr_level '{other}' (expected accurate or fast)"
            ))),
        }
    }

    pub fn as_str(self) -> &'static str {
        match self {
            Self::Accurate => "accurate",
            Self::Fast => "fast",
        }
    }
}

#[derive(serde::Serialize, serde::Deserialize)]
struct WorkerRequest {
    width: u32,
    height: u32,
    level: String,
}

#[derive(serde::Serialize, serde::Deserialize)]
struct WorkerReply {
    ok: bool,
    #[serde(default)]
    out: Option<OcrOut>,
    #[serde(default)]
    error: Option<ApiError>,
}

/// Run one OCR call in this process (used by the `__ocr` worker command).
pub fn recognize_direct(
    pixels: &[u8],
    width: u32,
    height: u32,
    level: OcrLevel,
) -> Result<OcrOut, ApiError> {
    #[cfg(target_os = "macos")]
    {
        mac::recognize(pixels, width, height, level)
    }
    #[cfg(not(target_os = "macos"))]
    {
        let _ = (pixels, width, height, level);
        Err(ApiError::new(
            ErrorCode::InputUnavailable,
            "native OCR is only available on macOS",
        ))
    }
}

/// Hidden `__ocr` subcommand: read `{width,height,level}\n` + raw RGBA8 bytes
/// per request from stdin (looping) and write one JSON `WorkerReply` line.
pub fn worker_main() -> i32 {
    use std::io::{BufRead, BufReader, Read, Write};

    let stdin = std::io::stdin();
    let mut reader = BufReader::new(stdin.lock());
    let stdout = std::io::stdout();
    let mut out = stdout.lock();
    loop {
        let mut header = String::new();
        match reader.read_line(&mut header) {
            Ok(0) => return 0,
            Ok(_) => {}
            Err(_) => return 1,
        }
        if header.trim().is_empty() {
            continue;
        }
        let reply = match serde_json::from_str::<WorkerRequest>(&header) {
            Err(e) => WorkerReply {
                ok: false,
                out: None,
                error: Some(ApiError::bad_request(format!("bad OCR request: {e}"))),
            },
            Ok(req) => {
                let len = req.width as usize * req.height as usize * 4;
                if len == 0 || len > 256 * 1024 * 1024 {
                    WorkerReply {
                        ok: false,
                        out: None,
                        error: Some(ApiError::bad_request("bad OCR frame size")),
                    }
                } else {
                    let mut pixels = vec![0u8; len];
                    if reader.read_exact(&mut pixels).is_err() {
                        return 1;
                    }
                    match OcrLevel::parse(Some(&req.level)).and_then(|level| {
                        recognize_direct(&pixels, req.width, req.height, level)
                    }) {
                        Ok(out) => WorkerReply {
                            ok: true,
                            out: Some(out),
                            error: None,
                        },
                        Err(error) => WorkerReply {
                            ok: false,
                            out: None,
                            error: Some(error),
                        },
                    }
                }
            }
        };
        let line = serde_json::to_string(&reply).unwrap_or_else(|_| "{\"ok\":false}".into());
        if writeln!(out, "{line}").is_err() || out.flush().is_err() {
            return 0;
        }
    }
}

/// Recognize text lines in an RGBA8 frame buffer. `Accurate` falls back to
/// `Fast` when the accurate detector fails or times out (and stays on `Fast`
/// for the rest of this daemon's life), so OCR never blocks the caller.
pub fn recognize_rgba(
    pixels: Vec<u8>,
    width: u32,
    height: u32,
    level: OcrLevel,
) -> Result<OcrOut, ApiError> {
    #[cfg(target_os = "macos")]
    {
        worker::recognize(pixels, width, height, level)
    }
    #[cfg(not(target_os = "macos"))]
    {
        let _ = (pixels, width, height, level);
        Err(ApiError::new(
            ErrorCode::InputUnavailable,
            "native OCR is only available on macOS",
        ))
    }
}

#[cfg(target_os = "macos")]
mod worker {
    use super::*;
    use std::io::{BufRead, BufReader, Write};
    use std::os::unix::io::AsRawFd;
    use std::process::{Child, ChildStdin, ChildStdout, Command, Stdio};
    use std::sync::Mutex;
    use std::sync::atomic::{AtomicBool, Ordering};

    struct Worker {
        child: Child,
        stdin: ChildStdin,
        stdout: BufReader<ChildStdout>,
    }

    static WORKER: Mutex<Option<Worker>> = Mutex::new(None);
    /// Set after the accurate detector fails or times out; later calls use fast.
    static ACCURATE_UNAVAILABLE: AtomicBool = AtomicBool::new(false);
    /// Warm requests are bounded; the first request in a fresh worker includes
    /// Vision model loading.
    const WARM_TIMEOUT_MS: i32 = 1500;
    const COLD_TIMEOUT_MS: i32 = 5000;

    fn spawn() -> Result<Worker, ApiError> {
        let exe = std::env::current_exe().map_err(|e| {
            ApiError::new(
                ErrorCode::InputUnavailable,
                format!("cannot locate the skydrive executable for OCR: {e}"),
            )
        })?;
        let mut child = Command::new(exe)
            .arg("__ocr")
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::null())
            .spawn()
            .map_err(|e| {
                ApiError::new(
                    ErrorCode::InputUnavailable,
                    format!("could not start the OCR worker: {e}"),
                )
            })?;
        let stdin = child.stdin.take().ok_or_else(|| {
            ApiError::new(ErrorCode::InputUnavailable, "OCR worker has no stdin")
        })?;
        let stdout = child.stdout.take().ok_or_else(|| {
            ApiError::new(ErrorCode::InputUnavailable, "OCR worker has no stdout")
        })?;
        Ok(Worker {
            child,
            stdin,
            stdout: BufReader::new(stdout),
        })
    }

    fn dispose(slot: &mut Option<Worker>) {
        if let Some(mut worker) = slot.take() {
            let _ = worker.child.kill();
            let _ = worker.child.wait();
        }
    }

    fn wait_readable(fd: i32, timeout_ms: i32) -> Result<bool, ApiError> {
        let mut pfd = libc::pollfd {
            fd,
            events: libc::POLLIN,
            revents: 0,
        };
        let rc = unsafe { libc::poll(&mut pfd, 1, timeout_ms) };
        if rc < 0 {
            return Err(ApiError::new(
                ErrorCode::InputUnavailable,
                "OCR worker poll failed",
            ));
        }
        Ok(rc > 0)
    }

    fn request_once(
        pixels: &[u8],
        width: u32,
        height: u32,
        level: OcrLevel,
    ) -> Result<OcrOut, ApiError> {
        let mut slot = WORKER.lock().unwrap_or_else(|e| e.into_inner());
        let mut spawned = false;
        if slot.is_none() {
            *slot = Some(spawn()?);
            spawned = true;
        }
        let timeout_ms = if spawned {
            COLD_TIMEOUT_MS
        } else {
            WARM_TIMEOUT_MS
        };
        let header = serde_json::to_string(&WorkerRequest {
            width,
            height,
            level: level.as_str().to_string(),
        })
        .map_err(|e| ApiError::new(ErrorCode::InputUnavailable, e.to_string()))?;

        let result: Result<OcrOut, ApiError> = {
            let worker = slot.as_mut().expect("worker present");
            let write = (|| -> std::io::Result<()> {
                worker.stdin.write_all(header.as_bytes())?;
                worker.stdin.write_all(b"\n")?;
                worker.stdin.write_all(pixels)?;
                worker.stdin.flush()
            })();
            match write {
                Err(e) => Err(ApiError::new(
                    ErrorCode::InputUnavailable,
                    format!("OCR worker write failed: {e}"),
                )),
                Ok(()) => match wait_readable(worker.stdout.get_ref().as_raw_fd(), timeout_ms) {
                    Err(e) => Err(e),
                    Ok(false) => Err(ApiError::new(
                        ErrorCode::Timeout,
                        format!(
                            "native OCR did not finish within {timeout_ms} ms (the system Vision service may be busy)"
                        ),
                    )),
                    Ok(true) => {
                        let mut line = String::new();
                        match worker.stdout.read_line(&mut line) {
                            Ok(0) => Err(ApiError::new(
                                ErrorCode::InputUnavailable,
                                "OCR worker closed its output",
                            )),
                            Err(e) => Err(ApiError::new(
                                ErrorCode::InputUnavailable,
                                format!("OCR worker read failed: {e}"),
                            )),
                            Ok(_) => match serde_json::from_str::<WorkerReply>(line.trim()) {
                                Ok(reply) if reply.ok => reply.out.ok_or_else(|| {
                                    ApiError::new(
                                        ErrorCode::InputUnavailable,
                                        "OCR worker returned no result",
                                    )
                                }),
                                Ok(reply) => Err(reply.error.unwrap_or_else(|| {
                                    ApiError::new(
                                        ErrorCode::InputUnavailable,
                                        "OCR worker failed",
                                    )
                                })),
                                Err(e) => Err(ApiError::new(
                                    ErrorCode::InputUnavailable,
                                    format!("OCR worker reply is invalid: {e}"),
                                )),
                            },
                        }
                    }
                },
            }
        };
        // A timeout or broken pipe leaves the child unusable: kill it so the
        // next request starts clean (a hung Vision call cannot block us).
        if let Err(err) = &result {
            if matches!(
                err.code,
                ErrorCode::Timeout | ErrorCode::InputUnavailable
            ) {
                dispose(&mut slot);
            }
        }
        result
    }

    pub fn recognize(
        pixels: Vec<u8>,
        width: u32,
        height: u32,
        level: OcrLevel,
    ) -> Result<OcrOut, ApiError> {
        if level == OcrLevel::Fast || ACCURATE_UNAVAILABLE.load(Ordering::Relaxed) {
            return request_once(&pixels, width, height, OcrLevel::Fast);
        }
        match request_once(&pixels, width, height, OcrLevel::Accurate) {
            Ok(out) => Ok(out),
            Err(first_err) => {
                ACCURATE_UNAVAILABLE.store(true, Ordering::Relaxed);
                match request_once(&pixels, width, height, OcrLevel::Fast) {
                    Ok(out) => Ok(out),
                    Err(_) => Err(first_err),
                }
            }
        }
    }
}

#[cfg(target_os = "macos")]
mod mac {
    use std::ffi::c_void;
    use std::time::Instant;

    use objc2::AllocAnyThread;
    use objc2::rc::Retained;
    use objc2_core_graphics::{
        CGDataProvider, CGImage, CGImageAlphaInfo, CGBitmapInfo,
    };
    use objc2_foundation::{NSArray, NSDictionary, NSString};
    use objc2_vision::{
        VNImageOption, VNImageRequestHandler, VNRecognizeTextRequest, VNRecognizedText,
        VNRecognizedTextObservation, VNRequest, VNRequestTextRecognitionLevel,
    };
    use objc2_core_foundation::CGRect;

    use super::OcrLevel;
    use crate::api::{ApiError, ErrorCode, OcrLine, OcrOut};

    pub fn recognize(
        rgba: &[u8],
        width: u32,
        height: u32,
        level: OcrLevel,
    ) -> Result<OcrOut, ApiError> {
        let started = Instant::now();
        let width = width as usize;
        let height = height as usize;
        if width == 0 || height == 0 {
            return Err(ApiError::bad_request("cannot OCR an empty frame"));
        }
        let row_bytes = width * 4;
        if rgba.len() < row_bytes * height {
            return Err(ApiError::bad_request("OCR frame buffer is too small"));
        }
        let (lines, error) = unsafe {
            let space = objc2_core_graphics::CGColorSpace::new_device_rgb()
                .ok_or_else(|| ApiError::new(ErrorCode::CaptureDenied, "no RGB color space"))?;
            let provider = CGDataProvider::with_data(
                std::ptr::null_mut(),
                rgba.as_ptr() as *const c_void,
                row_bytes * height,
                None,
            )
            .ok_or_else(|| ApiError::new(ErrorCode::CaptureDenied, "no CG data provider"))?;
            let bitmap_info = CGBitmapInfo(CGImageAlphaInfo::NoneSkipLast.0);
            let image = CGImage::new(
                width,
                height,
                8,
                32,
                row_bytes,
                Some(&space),
                bitmap_info,
                Some(&provider),
                std::ptr::null(),
                false,
                objc2_core_graphics::CGColorRenderingIntent::RenderingIntentDefault,
            )
            .ok_or_else(|| ApiError::new(ErrorCode::CaptureDenied, "could not build CGImage"))?;

            let request = VNRecognizeTextRequest::new();
            let recognition = match level {
                OcrLevel::Accurate => VNRequestTextRecognitionLevel::Accurate,
                OcrLevel::Fast => VNRequestTextRecognitionLevel::Fast,
            };
            request.setRecognitionLevel(recognition);
            // Language correction and automatic language detection are slow
            // paths; raw recognition is faster and enough for screen text.
            request.setUsesLanguageCorrection(false);
            request.setAutomaticallyDetectsLanguage(false);

            let options: Retained<NSDictionary<VNImageOption, objc2::runtime::AnyObject>> =
                NSDictionary::from_slices::<NSString>(&[], &[]);
            let handler = VNImageRequestHandler::initWithCGImage_options(
                VNImageRequestHandler::alloc(),
                &image,
                &options,
            );
            let req_ref: &VNRequest = &request;
            let requests: Retained<NSArray<VNRequest>> = NSArray::from_slice(&[req_ref]);
            let mut error: Option<Retained<objc2_foundation::NSError>> = None;
            if let Err(e) = handler.performRequests_error(&requests) {
                error = Some(e);
            }
            let mut lines: Vec<OcrLine> = Vec::new();
            if error.is_none() {
                if let Some(results) = request.results() {
                    for observation in results.iter() {
                        let obs: &VNRecognizedTextObservation = &observation;
                        let candidates = obs.topCandidates(1);
                        let Some(best) = candidates.firstObject() else {
                            continue;
                        };
                        let text_ref: &VNRecognizedText = &best;
                        let text = text_ref.string().to_string();
                        if text.trim().is_empty() {
                            continue;
                        }
                        let confidence = text_ref.confidence() as f32;
                        let bb: CGRect = obs.boundingBox();
                        // Vision uses a normalized bottom-left origin; convert
                        // to normalized top-left for the observation image.
                        let x = bb.origin.x;
                        let y = 1.0 - (bb.origin.y + bb.size.height);
                        let w = bb.size.width;
                        let h = bb.size.height;
                        let clamp = |v: f64| v.clamp(0.0, 1.0);
                        lines.push(OcrLine {
                            text,
                            confidence,
                            bbox: [
                                clamp(x) as f32,
                                clamp(y) as f32,
                                clamp(w) as f32,
                                clamp(h) as f32,
                            ],
                        });
                    }
                }
            }
            // Keep rgba/provider/image alive until requests finished.
            drop(image);
            drop(provider);
            drop(space);
            (lines, error)
        };
        if let Some(err) = error {
            return Err(ApiError::new(
                ErrorCode::InputUnavailable,
                format!("Vision OCR failed: {err}"),
            ));
        }
        Ok(OcrOut {
            lines,
            elapsed_ms: started.elapsed().as_millis().min(u64::MAX as u128) as u64,
            level: level.as_str().into(),
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn ocr_level_parses_names() {
        assert_eq!(OcrLevel::parse(None).unwrap(), OcrLevel::Accurate);
        assert_eq!(OcrLevel::parse(Some("accurate")).unwrap(), OcrLevel::Accurate);
        assert_eq!(OcrLevel::parse(Some("fast")).unwrap(), OcrLevel::Fast);
        assert!(OcrLevel::parse(Some("bogus")).is_err());
    }
}
