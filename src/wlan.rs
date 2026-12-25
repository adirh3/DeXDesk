use crate::runtime::AppState;
use anyhow::{bail, Context, Result};
use std::net::IpAddr;
use windows::{
    core::GUID,
    Networking::{Connectivity::NetworkInformation, HostNameType},
    Win32::{
        Foundation::{BOOL, HANDLE, WIN32_ERROR},
        NetworkManagement::WiFi::{
            wlan_interface_state_connected, wlan_intf_opcode_channel_number,
            wlan_intf_opcode_current_operation_mode, wlan_intf_opcode_interface_state,
            wlan_intf_opcode_media_streaming_mode, WlanCloseHandle, WlanFreeMemory, WlanOpenHandle,
            WlanQueryInterface, WlanSetInterface, DOT11_OPERATION_MODE_WFD_GROUP_OWNER,
            WLAN_API_VERSION_2_0, WLAN_INTF_OPCODE,
        },
    },
};

pub(crate) struct WlanPort<'a> {
    client: HANDLE,
    interface: GUID,
    streaming: bool,
    state: &'a AppState,
}

impl<'a> WlanPort<'a> {
    fn open(interface: GUID, state: &'a AppState) -> Result<Self> {
        let mut client = HANDLE::default();
        let mut version = 0;
        WIN32_ERROR(unsafe {
            WlanOpenHandle(WLAN_API_VERSION_2_0, None, &mut version, &mut client)
        })
        .ok()
        .context("Could not open the Windows WLAN service")?;
        Ok(Self {
            client,
            interface,
            streaming: false,
            state,
        })
    }

    pub(crate) fn hosted(state: &'a AppState) -> Result<Self> {
        const IEEE_802_11: u32 = 71;
        let mut found = None;
        for host in NetworkInformation::GetHostNames()? {
            if host.Type()? != HostNameType::Ipv4 {
                continue;
            }
            let adapter = host.IPInformation()?.NetworkAdapter()?;
            if adapter.IanaInterfaceType()? != IEEE_802_11 {
                continue;
            }
            let port = Self::open(adapter.NetworkAdapterId()?, state)?;
            if port.is_hosting()? {
                if found
                    .as_ref()
                    .is_some_and(|previous: &Self| previous.interface != port.interface)
                {
                    bail!("Multiple Wi-Fi Direct group owner ports are active");
                }
                found = Some(port);
            }
        }
        let port = found.context("No queryable Wi-Fi Direct group owner port")?;
        match port.query(wlan_intf_opcode_channel_number) {
            Ok(channel) => state.log(format!("Verified Wi-Fi Direct group on channel {channel}")),
            Err(error) => state.log(format!(
                "Verified Wi-Fi Direct group; channel unavailable: {error:#}"
            )),
        }
        Ok(port)
    }

    pub(crate) fn is_hosting(&self) -> Result<bool> {
        Ok(self.query(wlan_intf_opcode_current_operation_mode)?
            == DOT11_OPERATION_MODE_WFD_GROUP_OWNER
            && self.query(wlan_intf_opcode_interface_state)?
                == wlan_interface_state_connected.0 as u32)
    }

    fn query(&self, opcode: WLAN_INTF_OPCODE) -> Result<u32> {
        let mut size = 0;
        let mut data = std::ptr::null_mut();
        WIN32_ERROR(unsafe {
            WlanQueryInterface(
                self.client,
                &self.interface,
                opcode,
                None,
                &mut size,
                &mut data,
                None,
            )
        })
        .ok()?;
        if data.is_null() {
            bail!("Windows returned no Wi-Fi port value");
        }
        // Each queried property is a 32-bit value allocated by the WLAN service.
        unsafe {
            let value = (size as usize == std::mem::size_of::<u32>())
                .then(|| data.cast::<u32>().read_unaligned());
            WlanFreeMemory(data);
            value
        }
        .context("Invalid Windows Wi-Fi port value size")
    }

    pub(crate) fn request_streaming(local: IpAddr, state: &'a AppState) -> Result<Self> {
        // Infrastructure Wi-Fi and Wi-Fi Direct can share a radio. Request
        // streaming only on the adapter that owns the cast's local address.
        let local = local.to_string();
        let mut interface = None;
        for host in NetworkInformation::GetHostNames()? {
            if host.CanonicalName()? == local.as_str() {
                let id = host.IPInformation()?.NetworkAdapter()?.NetworkAdapterId()?;
                if interface.is_some_and(|previous| previous != id) {
                    bail!("More than one adapter owns the Wi-Fi Direct address");
                }
                interface = Some(id);
            }
        }
        let interface = interface.context("Windows did not identify the Wi-Fi Direct adapter")?;
        let mut port = Self::open(interface, state)?;
        port.set_streaming(true)?;
        port.streaming = true;
        Ok(port)
    }

    fn set_streaming(&self, enabled: bool) -> windows::core::Result<()> {
        let value = BOOL::from(enabled);
        WIN32_ERROR(unsafe {
            WlanSetInterface(
                self.client,
                &self.interface,
                wlan_intf_opcode_media_streaming_mode,
                std::mem::size_of_val(&value) as u32,
                std::ptr::from_ref(&value).cast(),
                None,
            )
        })
        .ok()
    }
}

impl Drop for WlanPort<'_> {
    fn drop(&mut self) {
        if self.streaming {
            if let Err(error) = self.set_streaming(false) {
                self.state.log(format!(
                    "Could not release Wi-Fi Direct streaming mode: {error}"
                ));
            }
        }
        if let Err(error) = WIN32_ERROR(unsafe { WlanCloseHandle(self.client, None) }).ok() {
            self.state
                .log(format!("Could not close the WLAN client: {error}"));
        }
    }
}
