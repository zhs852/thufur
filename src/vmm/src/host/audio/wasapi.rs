use super::{RATE, Ring};
use crate::{
    Error, Result,
    report::{self, Source},
};
use std::{
    os::windows::io::{AsRawHandle, OwnedHandle},
    ptr, slice,
    sync::Arc,
    thread::{self, JoinHandle},
};
use thufur_platform::event;
use windows::{
    Win32::{
        Foundation::{HANDLE, PROPERTYKEY, WAIT_EVENT, WAIT_OBJECT_0, WAIT_TIMEOUT},
        Media::{Audio::*, Multimedia::WAVE_FORMAT_IEEE_FLOAT},
        System::{
            Com::*,
            Threading::{SetEvent, WaitForMultipleObjects},
        },
    },
    core::{PCWSTR, Result as WinResult, implement},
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

/// How soon, in milliseconds, a device that failed opens again, unless the
/// default changes.
const REOPEN: u32 = 1000;
const WAIT_CHANGED: WAIT_EVENT = WAIT_EVENT(WAIT_OBJECT_0.0 + 1);
const WAIT_READY: WAIT_EVENT = WAIT_EVENT(WAIT_OBJECT_0.0 + 2);

/// Plays or records on the default device, whichever that is, until dropped.
pub struct Stream {
    stop: Arc<OwnedHandle>,
    worker: Option<JoinHandle<()>>,
}

fn raw(event: &OwnedHandle) -> HANDLE {
    HANDLE(event.as_raw_handle())
}

impl Stream {
    fn open<F: FnMut(&IAudioClient) -> WinResult<()>>(
        flow: EDataFlow,
        setup: impl Fn(&IAudioClient) -> WinResult<F> + Send + 'static,
    ) -> Result<Self> {
        let stop = Arc::new(event(true).map_err(|e| Error::Config(e.to_string()))?);
        let stopped = Arc::clone(&stop);
        let worker = thread::Builder::new()
            .name("audio".into())
            .spawn(move || {
                // SAFETY: All COM objects stay on this thread and drop before uninitialization.
                let result = unsafe {
                    CoInitializeEx(None, COINIT_MULTITHREADED)
                        .ok()
                        .and_then(|_| {
                            let result = follow(flow, setup, &stopped);
                            CoUninitialize();
                            result
                        })
                };
                if let Err(error) = result {
                    report::warning(Source::Vmm, format!("Audio stream stopped: {error}"));
                }
            })
            .map_err(|e| Error::Config(e.to_string()))?;
        Ok(Self {
            stop,
            worker: Some(worker),
        })
    }
}

impl Drop for Stream {
    fn drop(&mut self) {
        // SAFETY: The stream keeps its event open.
        let _ = unsafe { SetEvent(raw(&self.stop)) };
        let _ = self.worker.take().unwrap().join();
    }
}

/// Sets its event when `flow` has another default device.
#[implement(IMMNotificationClient)]
struct Defaults {
    flow: EDataFlow,
    changed: Arc<OwnedHandle>,
}

impl IMMNotificationClient_Impl for Defaults_Impl {
    fn OnDefaultDeviceChanged(&self, flow: EDataFlow, role: ERole, _: &PCWSTR) -> WinResult<()> {
        if (flow, role) == (self.flow, eConsole) {
            // SAFETY: The client keeps its event open.
            unsafe { SetEvent(raw(&self.changed))? };
        }
        Ok(())
    }
    fn OnDeviceStateChanged(&self, _: &PCWSTR, _: DEVICE_STATE) -> WinResult<()> {
        Ok(())
    }
    fn OnDeviceAdded(&self, _: &PCWSTR) -> WinResult<()> {
        Ok(())
    }
    fn OnDeviceRemoved(&self, _: &PCWSTR) -> WinResult<()> {
        Ok(())
    }
    fn OnPropertyValueChanged(&self, _: &PCWSTR, _: &PROPERTYKEY) -> WinResult<()> {
        Ok(())
    }
}

/// Streams with one default device after another until `stop`.
fn follow<F: FnMut(&IAudioClient) -> WinResult<()>>(
    flow: EDataFlow,
    setup: impl Fn(&IAudioClient) -> WinResult<F>,
    stop: &OwnedHandle,
) -> WinResult<()> {
    let (changed, ready) = (Arc::new(event(false)?), event(false)?);
    let events = [stop, &changed, &ready].map(raw);
    let defaults: IMMNotificationClient = Defaults {
        flow,
        changed: Arc::clone(&changed),
    }
    .into();
    // SAFETY: COM is initialized, and the events outlive what sets them.
    unsafe {
        let devices: IMMDeviceEnumerator = CoCreateInstance(&MMDeviceEnumerator, None, CLSCTX_ALL)?;
        devices.RegisterEndpointNotificationCallback(&defaults)?;
        let mut failed = false;
        loop {
            let result = stream(&devices, flow, &setup, &events);
            if let Err(error) = &result
                && !failed
            {
                report::warning(Source::Vmm, format!("No audio device: {error}"));
            }
            failed = result.is_err();
            let delay = if failed { REOPEN } else { 0 };
            if WaitForMultipleObjects(&events[..2], false, delay) == WAIT_OBJECT_0 {
                return devices.UnregisterEndpointNotificationCallback(&defaults);
            }
        }
    }
}

/// Streams with the default device until the first or second of `events`,
/// moving frames at each third.
///
/// # Safety
/// COM is initialized and the events are open.
unsafe fn stream<F: FnMut(&IAudioClient) -> WinResult<()>>(
    devices: &IMMDeviceEnumerator,
    flow: EDataFlow,
    setup: impl Fn(&IAudioClient) -> WinResult<F>,
    events: &[HANDLE; 3],
) -> WinResult<()> {
    // SAFETY: Only this thread accesses the buffers while the endpoint is active.
    unsafe {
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
        client.SetEventHandle(events[2])?;
        let mut next = setup(&client)?;
        client.Start()?;
        loop {
            match WaitForMultipleObjects(events, false, REOPEN) {
                WAIT_OBJECT_0 | WAIT_CHANGED => return client.Stop(),
                // A device that failed may set no event, but says so.
                WAIT_READY | WAIT_TIMEOUT => next(&client)?,
                _ => return Err(windows::core::Error::from_thread()),
            }
        }
    }
}

impl super::Output for Stream {
    fn start(rings: Vec<Arc<Ring>>) -> Result<Self> {
        // SAFETY: The unpadded part holds this many stereo frames until ReleaseBuffer.
        Self::open(eRender, move |client| unsafe {
            let output: IAudioRenderClient = client.GetService()?;
            let capacity = client.GetBufferSize()?;
            let rings = rings.clone();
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
            let ring = Arc::clone(&ring);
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
