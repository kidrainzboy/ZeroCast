use std::{sync::Arc, time::Instant};

use parking_lot::{Condvar, Mutex};
use windows::Win32::{
    Foundation::E_NOTIMPL,
    Media::MediaFoundation::{
        IMFAsyncCallback, IMFAsyncCallback_Impl, IMFAsyncResult, IMFMediaEventGenerator,
        MEError, METransformHaveOutput, METransformNeedInput, MF_E_SHUTDOWN,
    },
};
use windows_core::{IUnknownImpl, implement};

use crate::MediaError;

struct MftEventState {
    ev_gen: Option<IMFMediaEventGenerator>,
    need_input: usize,
    have_output: usize,
    error: Option<String>,
    closed: bool,
}

unsafe impl Send for MftEventState {}

struct MftEventShared {
    state: Mutex<MftEventState>,
    cvar: Condvar,
}

#[implement(IMFAsyncCallback)]
struct MftEventCallback {
    shared: Arc<MftEventShared>,
}

impl IMFAsyncCallback_Impl for MftEventCallback_Impl {
    fn GetParameters(&self, _pdwflags: *mut u32, _pdwqueue: *mut u32) -> windows_core::Result<()> {
        Err(E_NOTIMPL.into())
    }

    fn Invoke(&self, pasyncresult: Option<&IMFAsyncResult>) -> windows_core::Result<()> {
        let ev_gen = {
            let g = self.shared.state.lock();
            if g.closed {
                return Ok(());
            }
            match g.ev_gen.as_ref() {
                Some(ev_gen) => ev_gen.clone(),
                None => return Ok(()),
            }
        };

        let ev = match unsafe { ev_gen.EndGetEvent(pasyncresult) } {
            Ok(ev) => ev,
            Err(err) => {
                let mut g = self.shared.state.lock();
                if err.code() == MF_E_SHUTDOWN {
                    g.closed = true;
                } else if !g.closed && g.error.is_none() {
                    g.error = Some(format!("EndGetEvent: {err}"));
                }
                self.shared.cvar.notify_all();
                return Ok(());
            }
        };

        let ev_type = unsafe { ev.GetType() };
        let ev_status = unsafe { ev.GetStatus() };

        let mut should_rearm = false;
        {
            let mut g = self.shared.state.lock();
            if !g.closed {
                match ev_type {
                    Ok(t) if t == MEError.0 as u32 => {
                        let st = ev_status.unwrap_or_default();
                        if g.error.is_none() {
                            g.error = Some(format!("async MFT MEError: {st:?}"));
                        }
                    }
                    Ok(t) => {
                        if let Ok(st) = ev_status
                            && st.is_err()
                        {
                            if g.error.is_none() {
                                g.error = Some(format!("async MFT event error: {st:?}"));
                            }
                        } else if t == METransformNeedInput.0 as u32 {
                            g.need_input += 1;
                            should_rearm = true;
                        } else if t == METransformHaveOutput.0 as u32 {
                            g.have_output += 1;
                            should_rearm = true;
                        } else {
                            should_rearm = true;
                        }
                    }
                    Err(err) => {
                        if g.error.is_none() {
                            g.error = Some(format!("async MFT event GetType: {err}"));
                        }
                    }
                }
                self.shared.cvar.notify_all();
            }
        }

        if should_rearm {
            let cb = self.as_interface::<IMFAsyncCallback>();
            if let Err(err) = unsafe { ev_gen.BeginGetEvent(&*cb, None) } {
                let mut g = self.shared.state.lock();
                if err.code() == MF_E_SHUTDOWN {
                    g.closed = true;
                } else if !g.closed && g.error.is_none() {
                    g.error = Some(format!("BeginGetEvent rearm: {err}"));
                }
                self.shared.cvar.notify_all();
            }
        }

        Ok(())
    }
}

/// Event-driven wrapper around `IMFMediaEventGenerator::BeginGetEvent` + `IMFAsyncCallback`.
pub(crate) struct MftAsyncEvents {
    shared: Arc<MftEventShared>,
}

impl MftAsyncEvents {
    pub(crate) fn new(ev_gen: IMFMediaEventGenerator) -> Result<Self, MediaError> {
        let shared = Arc::new(MftEventShared {
            state: Mutex::new(MftEventState {
                ev_gen: Some(ev_gen.clone()),
                need_input: 0,
                have_output: 0,
                error: None,
                closed: false,
            }),
            cvar: Condvar::new(),
        });
        let cb: IMFAsyncCallback = MftEventCallback {
            shared: shared.clone(),
        }
        .into();
        let events = Self { shared };
        if let Err(err) = unsafe { ev_gen.BeginGetEvent(&cb, None) } {
            events.close();
            return Err(MediaError::CodecError(format!("BeginGetEvent: {err}")));
        }
        Ok(events)
    }

    pub(crate) fn take_ready(&self) -> Result<(usize, usize), MediaError> {
        let mut g = self.shared.state.lock();
        if let Some(err) = &g.error {
            return Err(MediaError::CodecError(err.clone()));
        }
        let need = g.need_input;
        let have = g.have_output;
        g.need_input = 0;
        g.have_output = 0;
        Ok((need, have))
    }

    pub(crate) fn wait_until(&self, deadline: Instant) -> Result<(usize, usize), MediaError> {
        let mut g = self.shared.state.lock();
        while g.need_input == 0 && g.have_output == 0 && g.error.is_none() && !g.closed {
            if Instant::now() >= deadline {
                break;
            }
            if self.shared.cvar.wait_until(&mut g, deadline).timed_out() {
                break;
            }
        }
        if let Some(err) = &g.error {
            return Err(MediaError::CodecError(err.clone()));
        }
        let need = g.need_input;
        let have = g.have_output;
        g.need_input = 0;
        g.have_output = 0;
        Ok((need, have))
    }

    pub(crate) fn close(&self) {
        let ev = {
            let mut g = self.shared.state.lock();
            g.closed = true;
            let ev = g.ev_gen.take();
            self.shared.cvar.notify_all();
            ev
        };
        drop(ev);
    }
}

impl Drop for MftAsyncEvents {
    fn drop(&mut self) {
        self.close();
    }
}
