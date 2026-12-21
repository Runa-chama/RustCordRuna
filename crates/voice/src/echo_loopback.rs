// RustCord addition (not from Serein); MIT OR Apache-2.0 like the rest of the crate.
//! The echo canceller's reference from the speakers themselves (Windows): a WASAPI loopback
//! capture of the output device that is playing the call. It hears every sound the PC plays
//! through the speakers (the call, other apps and whatever effects the audio driver applies)
//! as it is actually played, so Echo Cancellation removes the speaker sound that the
//! microphone picks up, not only the call's own mix. Where it cannot start, the call's own
//! mix stays the reference (`audio.rs`).
use crate::Frame;

#[cfg(target_os = "windows")]
#[allow(unsafe_code)]
mod imp {
    use super::*;
    use std::os::windows::io::{AsRawHandle, FromRawHandle, OwnedHandle};
    use std::sync::{
        Arc,
        atomic::{AtomicBool, Ordering},
        mpsc::{SyncSender, sync_channel},
    };
    use std::time::{Duration, Instant};
    use windows::{
        Win32::{
            Foundation::{E_FAIL, HANDLE, WAIT_OBJECT_0, WAIT_TIMEOUT},
            Media::Audio::{
                AUDCLNT_BUFFERFLAGS_SILENT, AUDCLNT_SHAREMODE_SHARED,
                AUDCLNT_STREAMFLAGS_AUTOCONVERTPCM, AUDCLNT_STREAMFLAGS_EVENTCALLBACK,
                AUDCLNT_STREAMFLAGS_LOOPBACK, IAudioCaptureClient, IAudioClient,
                IMMDeviceEnumerator, MMDeviceEnumerator, WAVEFORMATEX, eConsole, eRender,
            },
            System::{
                Com::{CLSCTX_ALL, COINIT_MULTITHREADED, CoCreateInstance, CoInitializeEx, CoUninitialize},
                Threading::{CreateEventW, WaitForSingleObject},
            },
        },
        core::{HSTRING, Result},
    };

    /// Mono 48 kHz samples per 20 ms reference frame.
    const FRAME: usize = 960;
    const RATE: f64 = 48_000.0;
    /// Channels in the loopback's format (stereo, averaged to mono).
    const CHANNELS: usize = 2;
    /// Reference frames the worker may lag behind before new ones are dropped (320 ms).
    const QUEUE: usize = 16;
    /// The pending loopback samples kept at most (3 s), a guard against a stuck clock.
    const MAX_PENDING: usize = 3 * 48_000;
    /// How long starting the capture may take before the call mix is used instead.
    const START_TIMEOUT: Duration = Duration::from_secs(2);

    /// What the speakers play, 20 ms mono 48 kHz frames, for the echo canceller.
    pub(crate) struct Loopback {
        frames: rtrb::Consumer<Frame>,
        stop: Arc<AtomicBool>,
        /// False once the capture thread has ended (a device change, a stream failure).
        alive: Arc<AtomicBool>,
        thread: Option<std::thread::JoinHandle<()>>,
    }
    impl Loopback {
        /// Start capturing what `output_id` (a cpal device id, `wasapi:<endpoint>`) plays.
        /// `None`: the loopback could not start; use the call's own mix.
        pub(crate) fn start(output_id: Option<&str>) -> Option<Self> {
            let (producer, consumer) = rtrb::RingBuffer::new(QUEUE);
            let stop = Arc::new(AtomicBool::new(false));
            let alive = Arc::new(AtomicBool::new(true));
            let (sender, receiver) = sync_channel::<bool>(1);
            let endpoint = output_id.map(str::to_string);
            let thread_stop = stop.clone();
            let thread_alive = alive.clone();
            let thread = std::thread::Builder::new()
                .name("rustcord-echo-loopback".into())
                .spawn(move || {
                    let result = run(endpoint.as_deref(), producer, &thread_stop, &sender);
                    thread_alive.store(false, Ordering::Release);
                    if let Err(error) = result {
                        if !thread_stop.load(Ordering::Acquire) {
                            // While starting, this reaches the waiting `start`; later it is
                            // only the log below.
                            let _ = sender.try_send(false);
                            log::info!(
                                "voice echo: speaker loopback unavailable ({error}); the call mix is the reference"
                            );
                        }
                    }
                })
                .ok()?;
            match receiver.recv_timeout(START_TIMEOUT) {
                Ok(true) => Some(Self {
                    frames: consumer,
                    stop,
                    alive,
                    thread: Some(thread),
                }),
                // The thread ended, reported a failure, or took too long: stop it and keep
                // the call's own mix as the reference.
                _ => {
                    stop.store(true, Ordering::Release);
                    None
                }
            }
        }
        /// The next 20 ms the speakers played, if one is ready.
        pub(crate) fn pop(&mut self) -> Option<Frame> {
            self.frames.pop().ok()
        }
        /// True while the capture is still running.
        pub(crate) fn alive(&self) -> bool {
            self.alive.load(Ordering::Acquire)
        }
    }
    impl Drop for Loopback {
        fn drop(&mut self) {
            self.stop.store(true, Ordering::Release);
            if let Some(thread) = self.thread.take() {
                let _ = thread.join();
            }
        }
    }

    fn run(
        endpoint: Option<&str>,
        frames: rtrb::Producer<Frame>,
        stop: &Arc<AtomicBool>,
        started: &SyncSender<bool>,
    ) -> Result<()> {
        // Everything COM on this dedicated thread, in one MTA.
        unsafe { CoInitializeEx(None, COINIT_MULTITHREADED).ok()? };
        let result = capture(endpoint, frames, stop, started);
        unsafe { CoUninitialize() };
        result
    }

    /// The Windows endpoint id inside a cpal device id (`wasapi:{...}`).
    fn endpoint_id(device_id: &str) -> &str {
        device_id.strip_prefix("wasapi:").unwrap_or(device_id)
    }

    fn capture(
        endpoint: Option<&str>,
        mut frames: rtrb::Producer<Frame>,
        stop: &Arc<AtomicBool>,
        started: &SyncSender<bool>,
    ) -> Result<()> {
        // Created first so it outlives the client and its capture service.
        let event = unsafe { CreateEventW(None, false, false, None)? };
        let event = unsafe { OwnedHandle::from_raw_handle(event.0) };
        let enumerator: IMMDeviceEnumerator =
            unsafe { CoCreateInstance(&MMDeviceEnumerator, None, CLSCTX_ALL)? };
        let device = match endpoint {
            Some(id) => unsafe { enumerator.GetDevice(&HSTRING::from(endpoint_id(id))) }
                .or_else(|_| unsafe { enumerator.GetDefaultAudioEndpoint(eRender, eConsole) })?,
            None => unsafe { enumerator.GetDefaultAudioEndpoint(eRender, eConsole)? },
        };
        let client: IAudioClient = unsafe { device.Activate(CLSCTX_ALL, None)? };
        let format = WAVEFORMATEX {
            wFormatTag: 3, // WAVE_FORMAT_IEEE_FLOAT
            nChannels: CHANNELS as u16,
            nSamplesPerSec: 48_000,
            nAvgBytesPerSec: 48_000 * 8,
            nBlockAlign: 8,
            wBitsPerSample: 32,
            cbSize: 0,
        };
        // The whole endpoint mix, converted to stereo 48 kHz float independently of the
        // physical output format.
        unsafe {
            client.Initialize(
                AUDCLNT_SHAREMODE_SHARED,
                AUDCLNT_STREAMFLAGS_LOOPBACK
                    | AUDCLNT_STREAMFLAGS_EVENTCALLBACK
                    | AUDCLNT_STREAMFLAGS_AUTOCONVERTPCM,
                0,
                0,
                &format,
                None,
            )?;
        }
        let capture: IAudioCaptureClient = unsafe { client.GetService()? };
        unsafe { client.SetEventHandle(HANDLE(event.as_raw_handle()))? };
        if stop.load(Ordering::Acquire) {
            return Ok(());
        }
        unsafe { client.Start()? };
        let _ = started.try_send(true);
        let result = packets(&capture, &event, &mut frames, stop);
        let stopped = unsafe { client.Stop() };
        result.and(stopped)
    }

    /// Drains the loopback into 20 ms reference frames on a wall-clock clock: silence when
    /// nothing has played keeps the echo canceller's render stream in step with the
    /// microphone's capture stream.
    fn packets(
        capture: &IAudioCaptureClient,
        event: &OwnedHandle,
        frames: &mut rtrb::Producer<Frame>,
        stop: &AtomicBool,
    ) -> Result<()> {
        let start = Instant::now();
        let mut pending: Vec<f32> = Vec::with_capacity(48_000);
        let mut head = 0usize;
        let mut frame = [0.0f32; FRAME];
        let mut emitted: u64 = 0;
        while !stop.load(Ordering::Acquire) {
            match unsafe { WaitForSingleObject(HANDLE(event.as_raw_handle()), 5) } {
                WAIT_OBJECT_0 | WAIT_TIMEOUT => {}
                _ => return Err(E_FAIL.into()),
            }
            for _ in 0..64 {
                if stop.load(Ordering::Acquire) {
                    break;
                }
                if unsafe { capture.GetNextPacketSize()? } == 0 {
                    break;
                }
                let (mut data, mut count, mut flags) = (std::ptr::null_mut(), 0u32, 0u32);
                unsafe { capture.GetBuffer(&mut data, &mut count, &mut flags, None, None)? };
                let samples = count as usize;
                let silent = flags & AUDCLNT_BUFFERFLAGS_SILENT.0 as u32 != 0;
                let valid = silent
                    || (!data.is_null() && data.align_offset(std::mem::align_of::<f32>()) == 0);
                if valid && samples != 0 {
                    if silent || data.is_null() {
                        pending.resize(pending.len() + samples, 0.0);
                    } else {
                        // WASAPI guarantees the initialized format until ReleaseBuffer.
                        let interleaved =
                            unsafe { std::slice::from_raw_parts(data.cast::<f32>(), samples * CHANNELS) };
                        pending.reserve(samples);
                        for pair in interleaved.chunks_exact(CHANNELS) {
                            pending.push((pair[0] + pair[1]) * 0.5);
                        }
                    }
                }
                unsafe { capture.ReleaseBuffer(count)? };
                if !valid {
                    return Err(E_FAIL.into());
                }
                // A very late consumer must not keep seconds of stale audio.
                let buffered = pending.len() - head;
                if buffered > MAX_PENDING {
                    head = pending.len() - MAX_PENDING;
                }
                if head > 48_000 {
                    pending.drain(..head);
                    head = 0;
                }
            }
            // One 20 ms frame per 20 ms of wall clock; whatever the loopback has not
            // delivered yet is silence, as when the endpoint is quiet.
            let due = ((Instant::now() - start).as_secs_f64() * RATE / FRAME as f64) as u64;
            while emitted < due {
                for sample in &mut frame {
                    *sample = if head < pending.len() {
                        let value = pending[head];
                        head += 1;
                        if value.is_finite() { value.clamp(-1.0, 1.0) } else { 0.0 }
                    } else {
                        0.0
                    };
                }
                let _ = frames.push(frame);
                emitted += 1;
            }
        }
        Ok(())
    }
}

#[cfg(not(target_os = "windows"))]
mod imp {
    use crate::Frame;

    /// No loopback capture here: the call's own mix is the echo reference.
    pub(crate) struct Loopback;
    impl Loopback {
        pub(crate) fn start(_output_id: Option<&str>) -> Option<Self> {
            None
        }
        pub(crate) fn pop(&mut self) -> Option<Frame> {
            None
        }
        pub(crate) fn alive(&self) -> bool {
            false
        }
    }
}

pub(crate) use imp::Loopback;
