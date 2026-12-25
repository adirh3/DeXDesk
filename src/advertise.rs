use crate::{runtime::AppState, settings::WifiDirectMode};
use anyhow::{bail, Context, Result};
use std::{
    sync::{atomic::Ordering, Arc},
    thread,
    time::{Duration, Instant},
};
use windows::{
    core::{s, w, GUID},
    Devices::WiFiDirect::*,
    Win32::{
        Foundation::{FreeLibrary, HMODULE},
        System::LibraryLoader::{GetProcAddress, LoadLibraryW},
    },
};

type Open = unsafe extern "system" fn(u32, *mut u32, *mut isize) -> u32;
type Close = unsafe extern "system" fn(isize) -> u32;
type Notify = unsafe extern "system" fn(GUID, u32, *const u8) -> u32;

pub struct Advertisement {
    publisher: Option<WiFiDirectAdvertisementPublisher>,
    pub listener: WiFiDirectConnectionListener,
    module: HMODULE,
    close: Close,
    notify: Notify,
    handle: isize,
    enabled: bool,
    sink: bool,
    state: Arc<AppState>,
}

impl Advertisement {
    pub fn new(state: Arc<AppState>) -> Result<Self> {
        unsafe {
            let listener = WiFiDirectConnectionListener::new()?;
            let module = LoadLibraryW(w!("wlanapi.dll"))?;
            let functions = (|| -> Result<(Open, Close, Notify)> {
                let open = GetProcAddress(module, s!("WFDOpenHandle"))
                    .context("Windows does not expose WFDOpenHandle")?;
                let close = GetProcAddress(module, s!("WFDCloseHandle"))
                    .context("Windows does not expose WFDCloseHandle")?;
                let notify = GetProcAddress(module, s!("WlanNotifyVsIeProviderInt")).context(
                    "This Windows version does not expose the Miracast advertisement provider",
                )?;
                Ok((
                    std::mem::transmute::<unsafe extern "system" fn() -> isize, Open>(open),
                    std::mem::transmute::<unsafe extern "system" fn() -> isize, Close>(close),
                    std::mem::transmute::<unsafe extern "system" fn() -> isize, Notify>(notify),
                ))
            })();
            let (open, close, notify) = match functions {
                Ok(v) => v,
                Err(e) => {
                    let _ = FreeLibrary(module);
                    return Err(e);
                }
            };
            let mut handle = 0;
            let mut version = 0;
            let result = open(1, &mut version, &mut handle);
            if result != 0 {
                let _ = FreeLibrary(module);
                bail!("Windows could not open Miracast (error {result})");
            }
            Ok(Self {
                publisher: None,
                listener,
                module,
                close,
                notify,
                handle,
                enabled: false,
                sink: false,
                state,
            })
        }
    }
    pub fn start(&mut self, preferred: WifiDirectMode) -> Result<WifiDirectMode> {
        let mode = match self.start_publisher(preferred) {
            Ok(()) => preferred,
            Err(error)
                if preferred == WifiDirectMode::PcHosted
                    && self.state.running.load(Ordering::Acquire) =>
            {
                self.state.log(format!(
                    "Could not host Wi-Fi Direct: {error:#}; restoring Windows negotiation"
                ));
                self.stop_publisher()?;
                self.start_publisher(WifiDirectMode::Negotiated)?;
                WifiDirectMode::Negotiated
            }
            Err(error) => return Err(error),
        };
        self.command(0, 0, 7236)?;
        self.enabled = true;
        self.command(3, 1, 0)?;
        self.sink = true;
        self.state.log(format!(
            "Windows-native Miracast advertisement is active (Wi-Fi Direct: {mode:?})"
        ));
        Ok(mode)
    }
    pub fn pause_sink(&mut self) -> Result<()> {
        // Withdraw only the Miracast advertisement. Stopping the publisher
        // itself could tear down the group carrying the active phone.
        if self.sink {
            self.command(3, 0, 0)?;
            self.sink = false;
        }
        if self.enabled {
            self.command(1, 0, 0)?;
            self.enabled = false;
        }
        Ok(())
    }
    pub fn is_active(&self) -> Result<bool> {
        match &self.publisher {
            Some(publisher) => {
                Ok(self.sink
                    && publisher.Status()? == WiFiDirectAdvertisementPublisherStatus::Started)
            }
            None => Ok(false),
        }
    }
    fn configured_publisher(mode: WifiDirectMode) -> Result<WiFiDirectAdvertisementPublisher> {
        let publisher = WiFiDirectAdvertisementPublisher::new()?;
        let advertisement = publisher.Advertisement()?;
        advertisement.SetIsAutonomousGroupOwnerEnabled(mode == WifiDirectMode::PcHosted)?;
        // An autonomous group advertises on its own channel. Also advertising
        // the standalone device can invite a reconnect to a different group.
        if mode == WifiDirectMode::Negotiated {
            advertisement.SetListenStateDiscoverability(
                WiFiDirectAdvertisementListenStateDiscoverability::Intensive,
            )?;
        }
        Ok(publisher)
    }
    fn start_publisher(&mut self, mode: WifiDirectMode) -> Result<()> {
        if !self.state.running.load(Ordering::Acquire) {
            bail!("The receiver was stopped");
        }
        let publisher = Self::configured_publisher(mode)?;
        publisher
            .Start()
            .context("Windows could not start Wi-Fi Direct. Check that Wi-Fi is on")?;
        let publisher = self.publisher.insert(publisher);
        let deadline = Instant::now() + Duration::from_secs(8);
        loop {
            if !self.state.running.load(Ordering::Acquire) {
                bail!("The receiver was stopped");
            }
            match publisher.Status()? {
                WiFiDirectAdvertisementPublisherStatus::Started => break,
                WiFiDirectAdvertisementPublisherStatus::Aborted => {
                    bail!("Wi-Fi Direct could not start. Turn on Wi-Fi and close other wireless-display receivers.");
                }
                _ => {}
            }
            if Instant::now() >= deadline {
                bail!("Wi-Fi Direct did not start in time. Check that Wi-Fi is on, then retry.");
            }
            thread::sleep(Duration::from_millis(40));
        }
        Ok(())
    }
    fn stop_publisher(&mut self) -> Result<()> {
        let Some(publisher) = self.publisher.take() else {
            return Ok(());
        };
        let stopped = |status| {
            matches!(
                status,
                WiFiDirectAdvertisementPublisherStatus::Stopped
                    | WiFiDirectAdvertisementPublisherStatus::Aborted
            )
        };
        if !stopped(publisher.Status()?) {
            publisher.Stop()?;
            let deadline = Instant::now() + Duration::from_secs(3);
            while self.state.running.load(Ordering::Acquire) && !stopped(publisher.Status()?) {
                if Instant::now() >= deadline {
                    bail!("Windows did not stop Wi-Fi Direct in time. Retry the receiver.");
                }
                thread::sleep(Duration::from_millis(40));
            }
        }
        Ok(())
    }
    fn command(&self, command: u32, role: u32, port: u32) -> Result<()> {
        let mut message = [0u8; 20];
        message[..4].copy_from_slice(&command.to_le_bytes());
        message[4..8].copy_from_slice(&role.to_le_bytes());
        message[16..].copy_from_slice(&port.to_le_bytes());
        let result = unsafe {
            (self.notify)(
                GUID::from_u128(0xb7d94b4d_5db1_4e70_b5c3_dd003eeebe66),
                20,
                message.as_ptr(),
            )
        };
        if result != 0 {
            bail!("Windows Miracast provider command {command} failed ({result})");
        }
        Ok(())
    }
}

impl Drop for Advertisement {
    fn drop(&mut self) {
        if self.sink {
            if let Err(e) = self.command(3, 0, 0) {
                self.state.log(format!("Could not clear sink mode: {e}"));
            }
        }
        if self.enabled {
            if let Err(e) = self.command(1, 0, 0) {
                self.state
                    .log(format!("Could not stop Miracast provider: {e}"));
            }
        }
        if let Err(e) = self.stop_publisher() {
            self.state.log(format!("Could not stop Wi-Fi Direct: {e}"));
        }
        unsafe {
            let result = (self.close)(self.handle);
            if result != 0 {
                self.state
                    .log(format!("Could not close WFD handle ({result})"));
            }
            let _ = FreeLibrary(self.module);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use windows::Win32::System::WinRT::{RoInitialize, RoUninitialize, RO_INIT_MULTITHREADED};

    #[test]
    fn hosted_groups_do_not_also_advertise_a_standalone_device() -> Result<()> {
        unsafe { RoInitialize(RO_INIT_MULTITHREADED)? };
        let [hosted, negotiated] =
            [WifiDirectMode::PcHosted, WifiDirectMode::Negotiated].map(|mode| -> Result<_> {
                let publisher = Advertisement::configured_publisher(mode)?;
                let ad = publisher.Advertisement()?;
                Ok((
                    ad.IsAutonomousGroupOwnerEnabled()?,
                    ad.ListenStateDiscoverability()?,
                ))
            });
        unsafe { RoUninitialize() };
        use WiFiDirectAdvertisementListenStateDiscoverability as Listen;
        assert_eq!(hosted?, (true, Listen::None));
        assert_eq!(negotiated?, (false, Listen::Intensive));
        Ok(())
    }
}
