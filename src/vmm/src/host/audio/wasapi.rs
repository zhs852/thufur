use super::{RATE, Ring};
use crate::{
    Error, Result,
    report::{self, Source},
};
use std::{
    os::windows::io::{AsRawHandle, FromRawHandle, OwnedHandle},
    ptr, slice,
    sync::{Arc, mpsc},
    thread::{self, JoinHandle},
};
use windows::{
    Win32::{
        Foundation::{HANDLE, WAIT_FAILED, WAIT_OBJECT_0},
        Media::{Audio::*, Multimedia::WAVE_FORMAT_IEEE_FLOAT},
        System::{
            Com::*,
            Threading::{CreateEventW, INFINITE, SetEvent, WaitForMultipleObjects},
        },
    },
    core::Result as WinResult,
};

const FORMAT: WAVEFORMATEX = WAVEFORMATEX {
    wFormatTag: WAVE_FORMAT_IEEE_FLOAT as u16,
    nChannels: 2,
    nSamplesPerSec: RATE,
    nAvgBytesPerSec: RATE * 8,
    nBlockAlign: 8,
    wBitsPerSample: 32,
    cbSize: 0,
};

pub struct Stream {
    stop: OwnedHandle,
    worker: Option<JoinHandle<()>>,
}

fn event() -> WinResult<OwnedHandle> {
    // SAFETY: Each successful call returns a new unnamed event.
    unsafe {
        Ok(OwnedHandle::from_raw_handle(
            CreateEventW(None, false, false, None)?.0,
        ))
    }
}

impl Stream {
    fn open<F>(
        flow: EDataFlow,
        setup: impl FnOnce(&IAudioClient) -> WinResult<F> + Send + 'static,
    ) -> Result<Self>
    where
        F: FnMut(&IAudioClient) -> WinResult<()>,
    {
        let (started, ready) = mpsc::sync_channel(0);
        let worker = thread::Builder::new()
            .name("audio".into())
            .spawn(move || {
                // SAFETY: All COM objects stay on this thread and drop before uninitialization.
                let result = unsafe {
                    CoInitializeEx(None, COINIT_MULTITHREADED)
                        .ok()
                        .and_then(|_| {
                            let result = run(flow, setup, &started);
                            CoUninitialize();
                            result
                        })
                };
                if let Err(error) = result
                    && started.send(Err(Error::Config(error.to_string()))).is_err()
                {
                    report::warning(Source::Vmm, format!("Audio stream stopped: {error}"));
                }
            })
            .map_err(|e| Error::Config(e.to_string()))?;
        let stop = ready.recv().map_err(|e| Error::Config(e.to_string()))??;
        Ok(Self {
            stop,
            worker: Some(worker),
        })
    }
}

impl Drop for Stream {
    fn drop(&mut self) {
        // SAFETY: The stop event remains open until the worker returns.
        let _ = unsafe { SetEvent(HANDLE(self.stop.as_raw_handle())) };
        let _ = self.worker.take().unwrap().join();
    }
}

fn run<F: FnMut(&IAudioClient) -> WinResult<()>>(
    flow: EDataFlow,
    setup: impl FnOnce(&IAudioClient) -> WinResult<F>,
    started: &mpsc::SyncSender<Result<OwnedHandle>>,
) -> WinResult<()> {
    let stop = event()?;
    let ready = event()?;
    let events = [HANDLE(stop.as_raw_handle()), HANDLE(ready.as_raw_handle())];
    // SAFETY: COM is initialized. Both events outlive the client and only
    // the worker accesses the buffers while the endpoint is active.
    unsafe {
        let devices: IMMDeviceEnumerator = CoCreateInstance(&MMDeviceEnumerator, None, CLSCTX_ALL)?;
        let device = devices.GetDefaultAudioEndpoint(flow, eConsole)?;
        let client: IAudioClient = device.Activate(CLSCTX_ALL, None)?;
        client.Initialize(
            AUDCLNT_SHAREMODE_SHARED,
            AUDCLNT_STREAMFLAGS_AUTOCONVERTPCM | AUDCLNT_STREAMFLAGS_EVENTCALLBACK,
            0,
            0,
            &FORMAT,
            None,
        )?;
        client.SetEventHandle(events[1])?;
        let mut next = setup(&client)?;
        client.Start()?;
        if started.send(Ok(stop)).is_ok() {
            loop {
                match WaitForMultipleObjects(&events, false, INFINITE) {
                    WAIT_OBJECT_0 => break,
                    WAIT_FAILED => return Err(windows::core::Error::from_thread()),
                    _ => next(&client)?,
                }
            }
        }
        client.Stop()
    }
}

impl super::Output for Stream {
    fn start(rings: Vec<Arc<Ring>>) -> Result<Self> {
        // SAFETY: The unpadded part holds this many stereo frames until ReleaseBuffer.
        Self::open(eRender, move |client| unsafe {
            let output: IAudioRenderClient = client.GetService()?;
            let capacity = client.GetBufferSize()?;
            Ok(move |client: &IAudioClient| {
                let count = capacity - client.GetCurrentPadding()?;
                if count == 0 {
                    return Ok(());
                }
                let data = output.GetBuffer(count)?.cast::<[f32; 2]>();
                data.write_bytes(0, count as usize);
                let frames = slice::from_raw_parts_mut(data, count as usize);
                for ring in &rings {
                    ring.mix(frames);
                }
                output.ReleaseBuffer(count, 0)
            })
        })
    }
}

impl super::Input for Stream {
    fn start(ring: Arc<Ring>) -> Result<Self> {
        // SAFETY: Each non-silent packet holds count stereo frames until ReleaseBuffer.
        Self::open(eCapture, move |client| unsafe {
            let input: IAudioCaptureClient = client.GetService()?;
            Ok(move |_: &IAudioClient| {
                while input.GetNextPacketSize()? != 0 {
                    let (mut data, mut count, mut flags) = (ptr::null_mut(), 0, 0);
                    input.GetBuffer(&mut data, &mut count, &mut flags, None, None)?;
                    let silent = flags & AUDCLNT_BUFFERFLAGS_SILENT.0 as u32 != 0;
                    for i in 0..count as usize {
                        ring.push(if silent {
                            [0.0; 2]
                        } else {
                            *data.cast::<[f32; 2]>().add(i)
                        });
                    }
                    input.ReleaseBuffer(count)?;
                }
                Ok(())
            })
        })
    }
}
