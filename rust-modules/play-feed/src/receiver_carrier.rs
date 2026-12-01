use crate::receiver::CARRIER_BYTES;
use std::collections::VecDeque;
use std::sync::{Arc, Mutex};

#[derive(Clone, Default)]
pub struct SessionCarrier(Arc<State>);

#[derive(Default)]
pub(crate) struct State {
    carrier: Mutex<Option<Carrier>>,
    #[cfg(all(target_arch = "arm", target_os = "linux"))]
    writes: Mutex<()>,
}

struct Carrier {
    _lease: std::fs::File,
    queued: VecDeque<(u64, Arc<[u8]>)>,
    serial: u64,
}

impl SessionCarrier {
    pub(crate) fn arm(&self) -> bool {
        #[cfg(all(target_arch = "arm", target_os = "linux"))]
        {
            let Ok(lease) = plx_os::tv::sound::hbr_lease() else {
                return false;
            };
            *self.0.carrier.lock().unwrap_or_else(|e| e.into_inner()) = Some(Carrier {
                _lease: lease,
                queued: VecDeque::new(),
                serial: 0,
            });
            *crate::shared::FEED_SHARED
                .receiver_carrier
                .lock()
                .unwrap_or_else(|e| e.into_inner()) = Arc::downgrade(&self.0);
            true
        }
        #[cfg(not(all(target_arch = "arm", target_os = "linux")))]
        false
    }

    pub(crate) fn stage(&self, burst: &[u8]) -> Option<u64> {
        if burst.len() != CARRIER_BYTES {
            return None;
        }
        let burst = Arc::from(burst);
        let mut state = self.0.carrier.lock().unwrap_or_else(|e| e.into_inner());
        let carrier = state.as_mut()?;
        // ponytail: bounded FIFO for one renderer. If writes reorder, match by renderer PTS.
        if carrier.queued.len() >= 256 {
            return None;
        }
        carrier.serial += 1;
        let serial = carrier.serial;
        carrier.queued.push_back((serial, burst));
        Some(serial)
    }

    pub(crate) fn reject(&self, serial: u64) {
        let mut state = self.0.carrier.lock().unwrap_or_else(|e| e.into_inner());
        if let Some(carrier) = state
            .as_mut()
            .filter(|c| c.queued.back().is_some_and(|b| b.0 == serial))
        {
            carrier.queued.pop_back();
        }
    }

    pub(crate) fn disarm(&self) {
        let carrier = self
            .0
            .carrier
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .take();
        drop(carrier);
    }

    pub(crate) fn active(&self) -> bool {
        self.0
            .carrier
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .is_some()
    }
}

// On 32-bit ARM the third variadic ioctl argument occupies the same register as a fixed argument.
// Only the measured 40-byte libkadaptor ES write is inspected, and only while a lease is held.
#[cfg(all(target_arch = "arm", target_os = "linux"))]
#[no_mangle]
unsafe extern "C" fn plx_receiver_ioctl(
    fd: libc::c_int,
    request: libc::c_ulong,
    arg: libc::c_ulong,
) -> libc::c_int {
    let forward = || unsafe { libc::syscall(libc::SYS_ioctl, fd, request, arg) as libc::c_int };
    if request != 0x4028_5207 || arg == 0 {
        return forward();
    }
    let active = crate::shared::FEED_SHARED
        .receiver_carrier
        .lock()
        .unwrap_or_else(|e| e.into_inner())
        .upgrade();
    let Some(active) = active else {
        return forward();
    };
    let _write = active.writes.lock().unwrap_or_else(|e| e.into_inner());
    let words = arg as *mut u32;
    if unsafe { *words.add(8) != 1 || *words.add(2) != 24_576 } {
        return forward();
    }
    let next = active
        .carrier
        .lock()
        .unwrap_or_else(|e| e.into_inner())
        .as_ref()
        .and_then(|carrier| carrier.queued.front().cloned());
    let Some((serial, chunk)) = next else {
        return forward();
    };
    let (buffer, len) = unsafe { (*words, *words.add(2)) };
    unsafe {
        *words = chunk.as_ptr() as usize as u32;
        *words.add(2) = chunk.len() as u32;
    }
    let ret = forward();
    unsafe {
        *words = buffer;
        *words.add(2) = len;
    }
    if ret >= 0 {
        let mut state = active.carrier.lock().unwrap_or_else(|e| e.into_inner());
        if let Some(carrier) = state
            .as_mut()
            .filter(|c| c.queued.front().is_some_and(|b| b.0 == serial))
        {
            carrier.queued.pop_front();
        }
    }
    ret
}
