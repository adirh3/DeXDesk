use crate::{
    advertise::Advertisement,
    media::NativeVideo,
    protocol::{self, RtpReorder, RtspFramer, VideoMode},
    runtime::{AppState, Phase, PhoneInput, STATE_CHANGED, VIDEO_STARTED, VIDEO_STOPPED},
    settings::{Quality, WifiDirectMode},
    transport_stream::TransportStream,
    wlan::WlanPort,
};
use anyhow::{bail, Context, Result};
use socket2::{Domain, Protocol, Socket, Type};
use std::{
    io::{self, Read, Write},
    net::{IpAddr, Shutdown, SocketAddr, TcpListener, TcpStream, UdpSocket},
    sync::{
        atomic::{AtomicBool, Ordering},
        mpsc, Arc,
    },
    thread,
    time::{Duration, Instant},
};
use windows::{
    core::HRESULT,
    Devices::WiFiDirect::*,
    Foundation::{AsyncStatus, TypedEventHandler},
    Win32::{
        Foundation::{
            ERROR_DEVICE_ENUMERATION_ERROR, ERROR_NOT_FOUND, ERROR_NOT_SUPPORTED, ERROR_TIMEOUT,
            E_FAIL, E_INVALIDARG, HWND,
        },
        System::WinRT::{RoInitialize, RoUninitialize, RO_INIT_MULTITHREADED},
    },
};

struct Apartment;
impl Apartment {
    fn new() -> Result<Self> {
        unsafe {
            RoInitialize(RO_INIT_MULTITHREADED)?;
        }
        Ok(Self)
    }
}
impl Drop for Apartment {
    fn drop(&mut self) {
        unsafe {
            RoUninitialize();
        }
    }
}

pub fn start(state: Arc<AppState>) -> thread::JoinHandle<()> {
    thread::spawn(move || {
        let result = run(&state);
        if let Err(error) = result {
            state.log(format!("Receiver stopped: {error:#}"));
            if state.running.load(Ordering::Acquire) {
                state.set_phase(Phase::ReceiverUnavailable(error.to_string()));
            }
        }
    })
}

fn run(state: &Arc<AppState>) -> Result<()> {
    let _apartment = Apartment::new()?;
    let guard = TcpListener::bind(("0.0.0.0", 7236)).context(
        "Could not open Miracast port 7236. Close Windows Wireless Display or any other receiver, then retry.",
    )?;
    guard.set_nonblocking(true)?;
    let mut mode = state.settings.lock().unwrap().wifi_direct_mode;
    let mut ready = Phase::Ready;
    let mut failures = 0;
    let mut restarting = false;
    while state.running.load(Ordering::Acquire) {
        state.set_phase(Phase::Starting);
        let started = Instant::now();
        match listen(state, &guard, mode, ready.clone()) {
            Ok(ListenerExit::Stopped) => break,
            Ok(ListenerExit::Rearm(next, phase)) => {
                mode = next;
                ready = phase;
                failures = 0;
                restarting = true;
            }
            Err(error) => {
                if !state.running.load(Ordering::Acquire) {
                    break;
                }
                if started.elapsed() >= Duration::from_secs(30) {
                    failures = 0;
                }
                if failures >= 3 || (!restarting && !error.is::<PublisherLost>()) {
                    return Err(error);
                }
                restarting = true;
                state.set_phase(Phase::Starting);
                let delay = Duration::from_secs(1 << failures);
                failures += 1;
                state.log(format!(
                    "Receiver unavailable: {error:#}; restarting in {delay:?}"
                ));
                let deadline = Instant::now() + delay;
                while state.running.load(Ordering::Acquire) && Instant::now() < deadline {
                    thread::sleep(Duration::from_millis(50));
                }
                ready = Phase::ReadyToRetry;
            }
        }
    }
    Ok(())
}

#[derive(Debug)]
struct PublisherLost;

impl std::fmt::Display for PublisherLost {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("Windows stopped Wi-Fi Direct. Wait for Wi-Fi to reconnect, then retry.")
    }
}

impl std::error::Error for PublisherLost {}

enum ListenerExit {
    Stopped,
    Rearm(WifiDirectMode, Phase),
}

struct Invitation {
    received: Instant,
    request: mpsc::Receiver<windows::core::Result<WiFiDirectConnectionRequest>>,
}

impl Invitation {
    fn acquire(&self, state: &AppState) -> Result<WiFiDirectConnectionRequest> {
        state.disconnect.store(false, Ordering::Release);
        state.session_active.store(true, Ordering::Release);
        state.set_phase(Phase::Connecting(None));
        state.log("Windows signalled an incoming Wi-Fi Direct request");
        loop {
            if stopping(state) {
                bail!("The Wi-Fi Direct connection was cancelled");
            }
            let remaining = WIFI_DIRECT_TIMEOUT.saturating_sub(self.received.elapsed());
            if remaining.is_zero() {
                return Err(WifiDirectFailure::TimedOut.into());
            }
            match self
                .request
                .recv_timeout(remaining.min(Duration::from_millis(50)))
            {
                Ok(result) => {
                    return result.context("Windows could not provide the Wi-Fi Direct request")
                }
                Err(mpsc::RecvTimeoutError::Timeout) => continue,
                Err(error) => return Err(error).context("The Wi-Fi Direct listener stopped"),
            }
        }
    }
}

fn close_request(state: &AppState, request: &WiFiDirectConnectionRequest) {
    if let Err(error) = request.Close() {
        state.log(format!("Could not close the Wi-Fi Direct request: {error}"));
    }
}

fn listen(
    state: &Arc<AppState>,
    guard: &TcpListener,
    preferred: WifiDirectMode,
    ready: Phase,
) -> Result<ListenerExit> {
    let (sender, requests) = mpsc::sync_channel(1);
    let mut advertisement = Advertisement::new(state.clone())?;
    let callback_state = state.clone();
    let request_pending = Arc::new(AtomicBool::new(false));
    let callback_pending = request_pending.clone();
    let token = advertisement
        .listener
        .ConnectionRequested(&TypedEventHandler::new(
            move |_: &Option<WiFiDirectConnectionListener>,
                  args: &Option<WiFiDirectConnectionRequestedEventArgs>| {
                let Some(args) = args else {
                    callback_state.log("Windows delivered an empty Wi-Fi Direct request");
                    return Ok(());
                };
                if !callback_state.running.load(Ordering::Acquire) {
                    return Ok(());
                }
                if callback_pending.swap(true, Ordering::AcqRel) {
                    callback_state.log(
                        "Ignored another connection request while a phone is already connected",
                    );
                    return Ok(());
                }
                // GetConnectionRequest must run in this callback and can block.
                // Wake the receiver first; a late reply belongs only to this invitation.
                let (reply, request) = mpsc::sync_channel(1);
                let invitation = Invitation {
                    received: Instant::now(),
                    request,
                };
                if sender.try_send(invitation).is_err() {
                    callback_state.log("Could not queue the Wi-Fi Direct invitation");
                    return Ok(());
                }
                if let Err(mpsc::SendError(Ok(request))) = reply.send(args.GetConnectionRequest()) {
                    close_request(&callback_state, &request);
                }
                Ok(())
            },
        ))?;
    let result = advertisement.start(preferred).and_then(|mode| {
        let port = if mode == WifiDirectMode::PcHosted {
            match WlanPort::hosted(state) {
                Ok(port) => Some(port),
                Err(error) => {
                    state.log(format!(
                        "Group port check unavailable: {error:#}; monitoring publisher status"
                    ));
                    None
                }
            }
        } else {
            None
        };
        verify_listener(&advertisement, port.as_ref())?;
        if !request_pending.load(Ordering::Acquire) {
            state.set_phase(ready);
        }
        receive_requests(
            state,
            guard,
            &requests,
            &request_pending,
            &mut advertisement,
            mode,
            port.as_ref(),
        )
    });
    request_pending.store(true, Ordering::Release);
    if let Err(error) = advertisement.listener.RemoveConnectionRequested(token) {
        state.log(format!(
            "Could not unregister Wi-Fi Direct requests: {error}"
        ));
    }
    result
}

fn verify_listener(advertisement: &Advertisement, port: Option<&WlanPort<'_>>) -> Result<()> {
    if !advertisement.is_active().context(PublisherLost)? {
        return Err(PublisherLost.into());
    }
    if let Some(port) = port {
        if !port.is_hosting().context(PublisherLost)? {
            return Err(PublisherLost.into());
        }
    }
    Ok(())
}

fn receive_requests(
    state: &Arc<AppState>,
    guard: &TcpListener,
    requests: &mpsc::Receiver<Invitation>,
    request_pending: &AtomicBool,
    advertisement: &mut Advertisement,
    mode: WifiDirectMode,
    port: Option<&WlanPort<'_>>,
) -> Result<ListenerExit> {
    let mut checked = Instant::now();
    while state.running.load(Ordering::Acquire) {
        let invitation = match requests.recv_timeout(Duration::from_millis(150)) {
            Ok(value) => value,
            Err(mpsc::RecvTimeoutError::Timeout) => {
                if matches!(*state.phase.lock().unwrap(), Phase::SwitchingMode)
                    && !request_pending.swap(true, Ordering::AcqRel)
                {
                    let next = mode.alternate();
                    state.log(format!("Switching Wi-Fi Direct from {mode:?} to {next:?}"));
                    return Ok(ListenerExit::Rearm(next, Phase::ReadyToRetry));
                }
                if checked.elapsed() >= Duration::from_secs(1)
                    && !request_pending.load(Ordering::Acquire)
                {
                    checked = Instant::now();
                    verify_listener(advertisement, port)?;
                }
                continue;
            }
            Err(error) => return Err(error.into()),
        };
        let request = match invitation.acquire(state) {
            Ok(request) => request,
            Err(error) => {
                state.session_active.store(false, Ordering::Release);
                let phase = if stopping(state) {
                    Phase::Ready
                } else {
                    state.log(format!("Could not acquire the invitation: {error:#}"));
                    Phase::Error(error.to_string())
                };
                return Ok(ListenerExit::Rearm(mode, phase));
            }
        };
        let requested = invitation.received;
        state.log(format!(
            "Wi-Fi Direct request acquired ({mode:?}) in {} ms",
            requested.elapsed().as_millis()
        ));
        let (joined, result) = match open_phone(state, &request, requested + WIFI_DIRECT_TIMEOUT) {
            Ok(device) => {
                state.log(format!(
                    "Windows opened the Wi-Fi Direct link in {} ms",
                    requested.elapsed().as_millis()
                ));
                (
                    true,
                    connect_phone(state, guard, device, mode, advertisement),
                )
            }
            Err(error) => {
                close_request(state, &request);
                (false, Err(error))
            }
        };
        drop(request);
        state.live.store(false, Ordering::Release);
        state.end_input();
        *state.mode.lock().unwrap() = None;
        state.frames.store(0, Ordering::Release);
        state.session_active.store(false, Ordering::Release);
        state.notify(VIDEO_STOPPED);
        if !state.running.load(Ordering::Acquire) {
            break;
        }
        let cancelled = state.disconnect.load(Ordering::Acquire);
        let preferred = state.settings.lock().unwrap().wifi_direct_mode;
        let (next, phase) =
            after_request(mode, preferred, joined, cancelled, result.as_ref().err());
        if let Err(error) = result {
            if !cancelled {
                state.log(format!("Connection ended: {error:#}"));
            }
        }
        // A real peer left. Retire its listener and group before advertising
        // again; Windows may still report Started on the old virtual port.
        if let Some(next) = next {
            state.set_phase(Phase::Starting);
            state.log(format!(
                "Releasing Wi-Fi Direct before advertising again ({next:?})"
            ));
            return Ok(ListenerExit::Rearm(next, phase));
        }
        verify_listener(advertisement, port)?;
        state.set_phase(phase);
        request_pending.store(false, Ordering::Release);
    }
    Ok(ListenerExit::Stopped)
}

fn after_request(
    mode: WifiDirectMode,
    preferred: WifiDirectMode,
    joined: bool,
    cancelled: bool,
    error: Option<&anyhow::Error>,
) -> (Option<WifiDirectMode>, Phase) {
    let restart = joined.then_some(mode);
    match error {
        None => (restart, Phase::Ready),
        Some(_) if cancelled => (restart, Phase::Ready),
        Some(error) => match retry_action(mode, preferred, error) {
            Some(Retry::KeepGroup) => (None, Phase::ReadyToRetry),
            Some(Retry::Publish(next)) => (Some(next), Phase::ReadyToRetry),
            None => (restart, Phase::Error(error.to_string())),
        },
    }
}

#[derive(Debug)]
enum WifiDirectFailure {
    Start(HRESULT),
    Operation(AsyncStatus, HRESULT),
    TimedOut,
    LinkLost,
}

impl std::fmt::Display for WifiDirectFailure {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::Start(code) => write!(
                f,
                "Windows could not start pairing (error 0x{:08X})",
                code.0
            ),
            Self::Operation(status, code) => write!(
                f,
                "Windows could not connect to the phone (status {}, error 0x{:08X})",
                status.0, code.0
            ),
            Self::TimedOut => write!(f, "The Wi-Fi Direct connection timed out"),
            Self::LinkLost => write!(f, "Windows disconnected the Wi-Fi Direct link"),
        }
    }
}

impl std::error::Error for WifiDirectFailure {}

#[derive(Debug, Eq, PartialEq)]
enum Retry {
    KeepGroup,
    Publish(WifiDirectMode),
}

fn retry_action(
    current: WifiDirectMode,
    preferred: WifiDirectMode,
    error: &anyhow::Error,
) -> Option<Retry> {
    let alternate = current.alternate();
    // A timeout is not proof that a previously successful host role is unsupported.
    let timeout_mode = if current == WifiDirectMode::PcHosted && current == preferred {
        current
    } else {
        alternate
    };
    match error.downcast_ref::<WifiDirectFailure>()? {
        WifiDirectFailure::LinkLost => Some(Retry::Publish(current)),
        WifiDirectFailure::TimedOut => Some(Retry::Publish(timeout_mode)),
        WifiDirectFailure::Start(code) | WifiDirectFailure::Operation(AsyncStatus::Error, code) => {
            if *code == ERROR_TIMEOUT.to_hresult() {
                return Some(Retry::Publish(timeout_mode));
            }
            // A failed lookup of the inviting peer doesn't mean the PC group
            // failed. Tearing it down also prevents the phone joining it directly.
            if *code == ERROR_DEVICE_ENUMERATION_ERROR.to_hresult() {
                return Some(match current {
                    WifiDirectMode::PcHosted => Retry::KeepGroup,
                    WifiDirectMode::Negotiated => Retry::Publish(WifiDirectMode::PcHosted),
                });
            }
            // Some drivers reject a standing group even though negotiation works.
            let hosting_rejected = current == WifiDirectMode::PcHosted
                && (matches!(*code, E_FAIL | E_INVALIDARG)
                    || *code == ERROR_NOT_SUPPORTED.to_hresult());
            (hosting_rejected || *code == ERROR_NOT_FOUND.to_hresult())
                .then_some(Retry::Publish(alternate))
        }
        WifiDirectFailure::Operation(..) => None,
    }
}

fn pairing_error(
    status: AsyncStatus,
    operation_code: HRESULT,
    result_code: HRESULT,
) -> anyhow::Error {
    // GetResults can report S_OK for a null device even when the operation failed.
    let code = if operation_code.is_err() {
        operation_code
    } else {
        result_code
    };
    if code.is_ok() {
        anyhow::anyhow!(
            "Windows returned no Wi-Fi Direct device (status {})",
            status.0
        )
    } else {
        WifiDirectFailure::Operation(status, code).into()
    }
}

// Windows can spend several seconds negotiating roles before starting its
// own 30-second association timeout. Don't re-advertise during that attempt.
const WIFI_DIRECT_TIMEOUT: Duration = Duration::from_secs(45);

fn open_phone(
    state: &AppState,
    request: &WiFiDirectConnectionRequest,
    deadline: Instant,
) -> Result<WiFiDirectDevice> {
    if stopping(state) {
        bail!("The Wi-Fi Direct connection was cancelled");
    }
    let information = request.DeviceInformation()?;
    let name = match information.Name() {
        Ok(name) => Some(name.to_string()).filter(|value| !value.trim().is_empty()),
        Err(error) => {
            state.log(format!("Windows could not read the phone name: {error}"));
            None
        }
    };
    state.set_phase(Phase::Connecting(name));
    if stopping(state) {
        bail!("The Wi-Fi Direct connection was cancelled");
    }
    if Instant::now() >= deadline {
        return Err(WifiDirectFailure::TimedOut.into());
    }
    // FromIdAsync handles pairing for an incoming invitation. Starting a
    // separate PairAsync here can reject an otherwise valid request.
    let operation = WiFiDirectDevice::FromIdAsync(&information.Id()?)
        .map_err(|error| WifiDirectFailure::Start(error.code()))?;
    let status = loop {
        let status = operation.Status()?;
        if status != AsyncStatus::Started {
            break status;
        }
        if stopping(state) {
            operation.Cancel()?;
            bail!("The Wi-Fi Direct connection was cancelled");
        }
        if Instant::now() >= deadline {
            operation.Cancel()?;
            return Err(WifiDirectFailure::TimedOut.into());
        }
        thread::sleep(Duration::from_millis(30));
    };
    match operation.GetResults() {
        Ok(result) => Ok(result),
        Err(error) => Err(pairing_error(status, operation.ErrorCode()?, error.code())),
    }
}

fn connect_phone(
    state: &Arc<AppState>,
    guard: &TcpListener,
    device: WiFiDirectDevice,
    mode: WifiDirectMode,
    advertisement: &mut Advertisement,
) -> Result<()> {
    let mut status_error = false;
    let mut disconnected = || match device.ConnectionStatus() {
        Ok(status) => {
            status_error = false;
            status == WiFiDirectConnectionStatus::Disconnected
        }
        Err(error) => {
            if !status_error {
                state.log(format!("Could not check the Wi-Fi Direct link: {error}"));
                status_error = true;
            }
            false
        }
    };
    let result = (|| -> Result<()> {
        if stopping(state) {
            return Ok(());
        }
        let endpoints = device.GetConnectionEndpointPairs()?;
        let mut peer = None;
        for endpoint in endpoints {
            let local = endpoint
                .LocalHostName()?
                .CanonicalName()?
                .to_string()
                .parse::<IpAddr>();
            let remote = endpoint
                .RemoteHostName()?
                .CanonicalName()?
                .to_string()
                .parse::<IpAddr>();
            if let (Ok(IpAddr::V4(local)), Ok(IpAddr::V4(remote))) = (local, remote) {
                peer = Some((IpAddr::V4(local), IpAddr::V4(remote)));
                break;
            }
        }
        let (local, remote) =
            peer.context("Windows did not provide IPv4 Wi-Fi Direct endpoints")?;
        // Only remember a role once Windows actually established the link.
        state.settings.lock().unwrap().wifi_direct_mode = mode;
        state.set_phase(Phase::Negotiating);
        let joined = Instant::now();
        state.log(format!("Wi-Fi Direct connected ({mode:?})"));
        match advertisement.pause_sink() {
            Ok(()) => state.log("Paused Miracast discovery for the active phone"),
            Err(error) => state.log(format!("Could not pause Miracast discovery: {error:#}")),
        }
        let _streaming = match WlanPort::request_streaming(local, state) {
            Ok(mode) => {
                state.log("Windows accepted Wi-Fi Direct media streaming mode");
                Some(mode)
            }
            Err(error) => {
                state.log(format!(
                    "Wi-Fi Direct media streaming mode unavailable: {error:#}"
                ));
                None
            }
        };
        let stream = control_connection(state, guard, local, SocketAddr::new(remote, 7236))?;
        state.log(format!(
            "RTSP control connected {} ms after Wi-Fi Direct",
            joined.elapsed().as_millis()
        ));
        session(state, stream, local, remote, &mut disconnected)
    })();
    let result = if result.as_ref().is_err_and(|e| !e.is::<WifiDirectFailure>())
        && !stopping(state)
        && disconnected()
    {
        result.context(WifiDirectFailure::LinkLost)
    } else {
        result
    };
    if let Err(error) = device.Close() {
        state.log(format!("Could not close the Wi-Fi Direct device: {error}"));
    }
    result
}

fn stopping(state: &AppState) -> bool {
    !state.running.load(Ordering::Acquire) || state.disconnect.load(Ordering::Acquire)
}

const TCP_CONNECT_TIMEOUT: Duration = Duration::from_secs(2);
const TCP_RETRY_DELAY: Duration = Duration::from_millis(250);
const TCP_ATTEMPTS: u8 = 3;
const TCP_WRITE_TIMEOUT: Duration = Duration::from_secs(2);

fn tcp(local: IpAddr, remote: SocketAddr, timeout: Duration) -> io::Result<TcpStream> {
    let socket = Socket::new(Domain::IPV4, Type::STREAM, Some(Protocol::TCP))?;
    socket.bind(&SocketAddr::new(local, 0).into())?;
    socket.connect_timeout(&remote.into(), timeout)?;
    let stream: TcpStream = socket.into();
    configure_tcp(&stream)?;
    Ok(stream)
}

fn retryable_dial(error: &io::Error) -> bool {
    matches!(
        error.kind(),
        io::ErrorKind::ConnectionRefused
            | io::ErrorKind::TimedOut
            | io::ErrorKind::HostUnreachable
            | io::ErrorKind::NetworkUnreachable
    )
}

fn control_connection(
    state: &AppState,
    guard: &TcpListener,
    local: IpAddr,
    remote: SocketAddr,
) -> Result<TcpStream> {
    let deadline = Instant::now() + Duration::from_secs(10);
    let mut next_dial = Instant::now();
    let mut attempts = 0;
    loop {
        if stopping(state) {
            bail!("The Miracast connection was cancelled");
        }
        let remaining = deadline.saturating_duration_since(Instant::now());
        if remaining.is_zero() {
            bail!("The phone did not start a Miracast session");
        }
        match guard.accept() {
            Ok((stream, address))
                if address.ip() == remote.ip() && stream.local_addr()?.ip() == local =>
            {
                return Ok(stream)
            }
            Ok(_) => state.log("Rejected an RTSP connection outside the Wi-Fi Direct link"),
            Err(error) if error.kind() == io::ErrorKind::WouldBlock => {}
            Err(error)
                if matches!(
                    error.kind(),
                    io::ErrorKind::ConnectionReset | io::ErrorKind::ConnectionAborted
                ) =>
            {
                state.log(format!("Discarded an abandoned RTSP connection: {error}"));
            }
            Err(error) => return Err(error.into()),
        }
        if attempts < TCP_ATTEMPTS && Instant::now() >= next_dial {
            attempts += 1;
            match tcp(local, remote, TCP_CONNECT_TIMEOUT.min(remaining)) {
                Ok(stream) => return Ok(stream),
                Err(error) => {
                    state.log(format!(
                        "Phone RTSP connection attempt {attempts} failed: {error}"
                    ));
                    if !retryable_dial(&error) {
                        attempts = TCP_ATTEMPTS;
                    }
                    next_dial = Instant::now() + TCP_RETRY_DELAY;
                }
            }
        }
        thread::sleep(Duration::from_millis(30));
    }
}

fn configure_tcp(stream: &TcpStream) -> io::Result<()> {
    stream.set_nonblocking(false)?;
    stream.set_nodelay(true)?;
    stream.set_read_timeout(Some(Duration::from_millis(120)))?;
    stream.set_write_timeout(Some(TCP_WRITE_TIMEOUT))?;
    Ok(())
}

fn udp_pair(local: IpAddr, state: &AppState) -> Result<(UdpSocket, UdpSocket)> {
    for _ in 0..24 {
        let socket = Socket::new(Domain::IPV4, Type::DGRAM, Some(Protocol::UDP))?;
        socket.set_recv_buffer_size(4 * 1024 * 1024)?;
        socket.bind(&SocketAddr::new(local, 0).into())?;
        let first: UdpSocket = socket.into();
        let port = first.local_addr()?.port();
        if port % 2 != 0 {
            continue;
        }
        match UdpSocket::bind(SocketAddr::new(local, port + 1)) {
            Ok(second) => {
                first.set_read_timeout(Some(Duration::from_millis(20)))?;
                second.set_nonblocking(true)?;
                return Ok((first, second));
            }
            Err(error)
                if matches!(
                    error.kind(),
                    std::io::ErrorKind::AddrInUse | std::io::ErrorKind::PermissionDenied
                ) =>
            {
                state.log(format!(
                    "Could not reserve the paired RTCP port: {error}; retrying an OS-selected pair"
                ));
            }
            Err(error) => return Err(error.into()),
        }
    }
    bail!("Windows could not reserve an RTP/RTCP port pair")
}

fn capabilities(request: &str, port: u16, quality: Quality) -> String {
    let rtp = format!("RTP/AVP/UDP;unicast {port} 0 mode=play");
    let values = [
        ("wfd_video_formats", quality.formats()),
        ("wfd_audio_codecs", "LPCM 00000002 00"),
        ("wfd_client_rtp_ports", rtp.as_str()),
        ("wfd_connector_type", "05"),
        ("wfd_idr_request_capability", "1"),
        (
            "wfd_uibc_capability",
            concat!(
                "input_category_list=GENERIC, HIDC;",
                "generic_cap_list=Mouse, SingleTouch, MultiTouch;",
                "hidc_cap_list=Keyboard/USB;port=none"
            ),
        ),
    ];
    let mut body = String::new();
    for name in request
        .lines()
        .map(|line| line.split(':').next().unwrap_or("").trim())
        .filter(|name| !name.is_empty())
    {
        let value = values
            .iter()
            .find(|(key, _)| name.eq_ignore_ascii_case(key))
            .map(|(_, value)| *value)
            .unwrap_or("none");
        body.push_str(&format!("{name}: {value}\r\n"));
    }
    body
}

fn write(stream: &mut TcpStream, message: String) -> Result<()> {
    stream
        .write_all(message.as_bytes())
        .context("Miracast control connection failed")
}

const RTSP_START_TIMEOUT: Duration = Duration::from_secs(20);
const FIRST_PICTURE_TIMEOUT: Duration = Duration::from_secs(15);

fn check_session_start(elapsed: Duration, playing: bool, picture_ready: bool) -> Result<()> {
    if !playing && elapsed >= RTSP_START_TIMEOUT {
        bail!("The phone did not finish setting up Miracast. End the cast on your Galaxy and try again.");
    }
    if playing && !picture_ready && elapsed >= FIRST_PICTURE_TIMEOUT {
        bail!("The phone connected, but no picture arrived. End the cast and try again.");
    }
    Ok(())
}

fn negotiation_time_left(elapsed: Duration) -> Result<Duration> {
    check_session_start(elapsed, false, false)?;
    Ok(RTSP_START_TIMEOUT - elapsed)
}

fn input_worker(
    state: Arc<AppState>,
    life: Arc<AtomicBool>,
    local: IpAddr,
    remote: SocketAddr,
    started: Instant,
) -> thread::JoinHandle<()> {
    *state.input.lock().unwrap() = PhoneInput::Connecting;
    thread::spawn(move || {
        let active = || life.load(Ordering::Acquire) && !stopping(&state);
        let connecting =
            || active() && matches!(*state.input.lock().unwrap(), PhoneInput::Connecting);
        let result = (|| -> Result<()> {
            let mut attempts = 0;
            // Only retry failed dials. Never reopen a channel that received
            // the descriptor or any keyboard/contact reports.
            let mut stream = loop {
                if !connecting() {
                    return Ok(());
                }
                let remaining = negotiation_time_left(started.elapsed())?;
                attempts += 1;
                match tcp(local, remote, TCP_CONNECT_TIMEOUT.min(remaining)) {
                    Ok(stream) => break stream,
                    Err(error) if attempts < TCP_ATTEMPTS && retryable_dial(&error) => {
                        state.log(format!(
                            "Phone input connection attempt {attempts} failed: {error}"
                        ));
                        thread::sleep(
                            TCP_RETRY_DELAY.min(negotiation_time_left(started.elapsed())?),
                        );
                    }
                    Err(error) => return Err(error).context("Could not start phone input"),
                }
            };
            if !connecting() {
                return Ok(());
            }
            let remaining = negotiation_time_left(started.elapsed())?;
            stream.set_write_timeout(Some(TCP_WRITE_TIMEOUT.min(remaining)))?;
            stream.write_all(&protocol::keyboard_descriptor())?;
            negotiation_time_left(started.elapsed())?;
            stream.set_write_timeout(Some(TCP_WRITE_TIMEOUT))?;
            let (sender, receiver) = mpsc::sync_channel(512);
            {
                let mut input = state.input.lock().unwrap();
                if !active() || !matches!(*input, PhoneInput::Connecting) {
                    return Ok(());
                }
                *input = PhoneInput::Ready {
                    sender,
                    interrupt: stream.try_clone()?,
                };
            }
            state.log("Phone input ready: generic pointer and native HID keyboard");
            state.notify(STATE_CHANGED);
            while active() {
                match receiver.recv_timeout(Duration::from_millis(100)) {
                    Ok(packet) => stream
                        .write_all(&packet)
                        .context("Input connection failed")?,
                    Err(mpsc::RecvTimeoutError::Timeout) => {}
                    Err(mpsc::RecvTimeoutError::Disconnected) => break,
                }
            }
            Ok(())
        })();
        if let Err(error) = result {
            if active() && !matches!(*state.input.lock().unwrap(), PhoneInput::Offline) {
                state.log(format!("{error:#}. Continuing video without phone input."));
            }
        }
        state.end_input();
    })
}

#[derive(Default)]
struct PictureRecovery {
    pending_loss: bool,
    last_request: Option<(Duration, u64)>,
    retries: u8,
}

impl PictureRecovery {
    fn needs_keyframe(&mut self, elapsed: Duration, frames: u64, loss: bool) -> bool {
        self.pending_loss |= loss;
        // Don't add a second large keyframe to the initial burst. If a
        // refresh was itself lost, retry only while decoding hasn't advanced.
        let stalled = match self.last_request {
            None => frames == 0 && elapsed >= Duration::from_millis(500),
            Some((sent, before)) => {
                if elapsed.saturating_sub(sent) < Duration::from_secs(1) {
                    return false;
                }
                frames == before && self.retries < 2
            }
        };
        if !self.pending_loss && !stalled {
            return false;
        }
        self.retries = if self.pending_loss || self.last_request.is_none() {
            0
        } else {
            self.retries + 1
        };
        self.last_request = Some((elapsed, frames));
        self.pending_loss = false;
        true
    }
}

fn session(
    state: &Arc<AppState>,
    mut stream: TcpStream,
    local: IpAddr,
    remote: IpAddr,
    mut disconnected: impl FnMut() -> bool,
) -> Result<()> {
    configure_tcp(&stream)?;
    let (rtp, rtcp) = udp_pair(local, state)?;
    let rtp_port = rtp.local_addr()?.port();
    let mut udp = Some((rtp, rtcp));
    let life = Arc::new(AtomicBool::new(true));
    let recover = Arc::new(AtomicBool::new(false));
    let mut video_thread = None;
    let mut input_thread = None;
    let mut playing = false;
    let mut input_sequence = None;
    let mut mode: Option<VideoMode> = None;
    let mut sequence = 0;
    let mut setup_sequence = None;
    let mut play_sequence = None;
    let mut session_id = String::new();
    let mut url = format!("rtsp://{remote}/wfd1.0/streamid=0");
    let mut uibc = String::new();
    let mut options = false;
    let mut framer = RtspFramer::default();
    let mut bytes = [0u8; 8192];
    let mut recovery = PictureRecovery::default();
    let mut stage_started = Instant::now();
    let mut link_checked = Instant::now();
    let quality = state.settings.lock().unwrap().quality;
    state.log(format!(
        "Starting Miracast; quality target: {}",
        quality.label()
    ));

    let result = (|| -> Result<()> {
        while !stopping(state) && life.load(Ordering::Acquire) {
            // RTSP may stay open after radio loss. Silence alone is normal on
            // an idle desktop, so only a confirmed disconnect ends playback.
            if link_checked.elapsed() >= Duration::from_secs(1) {
                if disconnected() {
                    return Err(WifiDirectFailure::LinkLost.into());
                }
                link_checked = Instant::now();
            }
            if playing
                && !state.live.load(Ordering::Acquire)
                && state.frames.load(Ordering::Acquire) > 0
            {
                state.live.store(true, Ordering::Release);
                state.log("First picture presented");
                state.notify(VIDEO_STARTED);
            }
            check_session_start(
                stage_started.elapsed(),
                playing,
                state.frames.load(Ordering::Acquire) > 0,
            )?;
            if playing
                && !session_id.is_empty()
                && recovery.needs_keyframe(
                    stage_started.elapsed(),
                    state.frames.load(Ordering::Acquire),
                    recover.swap(false, Ordering::AcqRel),
                )
            {
                sequence += 1;
                write(
                    &mut stream,
                    protocol::rtsp(
                        &format!("SET_PARAMETER {url} RTSP/1.0"),
                        sequence,
                        "wfd_idr_request\r\n",
                        &format!("Session: {session_id}\r\n"),
                    ),
                )?;
            }
            match stream.read(&mut bytes) {
                Ok(0) if state.live.load(Ordering::Acquire) => break,
                Ok(0) => bail!("The phone closed the connection before sending a picture"),
                Ok(count) => framer.push(&bytes[..count])?,
                Err(error)
                    if matches!(
                        error.kind(),
                        std::io::ErrorKind::WouldBlock | std::io::ErrorKind::TimedOut
                    ) =>
                {
                    continue
                }
                Err(error) => return Err(error.into()),
            }
            while let Some(message) = framer.next_message()? {
                if stopping(state) || !life.load(Ordering::Acquire) {
                    return Ok(());
                }
                check_session_start(
                    stage_started.elapsed(),
                    playing,
                    state.frames.load(Ordering::Acquire) > 0,
                )?;
                let received = message.sequence()?;
                if message.response() {
                    if input_sequence == Some(received) {
                        input_sequence = None;
                        if !message.start.starts_with("RTSP/1.0 200") {
                            state.log(format!(
                                "Phone declined input: {}. Continuing video only.",
                                message.start
                            ));
                            state.end_input();
                        }
                        continue;
                    }
                    if !message.start.starts_with("RTSP/1.0 200") {
                        bail!("The phone rejected a control request: {}", message.start);
                    }
                    if setup_sequence == Some(received) {
                        setup_sequence = None;
                        state.log("Miracast SETUP accepted; requesting playback");
                        session_id = message
                            .headers
                            .get("session")
                            .context("Missing Miracast session identifier")?
                            .split(';')
                            .next()
                            .unwrap_or("")
                            .to_owned();
                        sequence += 1;
                        play_sequence = Some(sequence);
                        write(
                            &mut stream,
                            protocol::rtsp(
                                &format!("PLAY {url} RTSP/1.0"),
                                sequence,
                                "",
                                &format!("Session: {session_id}\r\n"),
                            ),
                        )?;
                    } else if play_sequence == Some(received) {
                        play_sequence = None;
                        let selected = mode.context("The phone did not select a video format")?;
                        let negotiation_started = stage_started;
                        stage_started = Instant::now();
                        playing = true;
                        state.set_phase(Phase::WaitingForVideo);
                        state.log(format!(
                            "Miracast PLAY accepted: {}x{} at {} FPS",
                            selected.width, selected.height, selected.fps
                        ));
                        let (port, pointer, keyboard) = protocol::input_capability(&uibc);
                        if port == 0 || !pointer || !keyboard {
                            state.log("The phone did not offer the required keyboard and pointer. Continuing video only.");
                            continue;
                        }
                        let Ok(remaining) = negotiation_time_left(negotiation_started.elapsed())
                        else {
                            state.log("Input setup time expired. Continuing video only.");
                            continue;
                        };
                        sequence += 1;
                        input_sequence = Some(sequence);
                        stream.set_write_timeout(Some(TCP_WRITE_TIMEOUT.min(remaining)))?;
                        write(
                            &mut stream,
                            protocol::rtsp(
                                &format!("SET_PARAMETER {url} RTSP/1.0"),
                                sequence,
                                "wfd_uibc_setting: enable\r\n",
                                &format!("Session: {session_id}\r\n"),
                            ),
                        )?;
                        stream.set_write_timeout(Some(TCP_WRITE_TIMEOUT))?;
                        input_thread = Some(input_worker(
                            state.clone(),
                            life.clone(),
                            local,
                            SocketAddr::new(remote, port),
                            negotiation_started,
                        ));
                    }
                    continue;
                }
                match message.method() {
                    "OPTIONS" => {
                        write(
                            &mut stream,
                            protocol::rtsp(
                                "RTSP/1.0 200 OK",
                                received,
                                "",
                                "Public: org.wfa.wfd1.0, OPTIONS, GET_PARAMETER, SET_PARAMETER, SETUP, PLAY, TEARDOWN\r\n",
                            ),
                        )?;
                        if !options {
                            options = true;
                            sequence += 1;
                            write(
                                &mut stream,
                                protocol::rtsp(
                                    "OPTIONS * RTSP/1.0",
                                    sequence,
                                    "",
                                    "Require: org.wfa.wfd1.0\r\n",
                                ),
                            )?;
                        }
                    }
                    "GET_PARAMETER" => write(
                        &mut stream,
                        protocol::rtsp(
                            "RTSP/1.0 200 OK",
                            received,
                            &if message.body.is_empty() {
                                String::new()
                            } else {
                                capabilities(&message.body, rtp_port, quality)
                            },
                            "",
                        ),
                    )?,
                    "SET_PARAMETER" => {
                        let parameters = protocol::parameters(&message.body);
                        if let Some(value) = parameters.get("wfd_video_formats") {
                            let selected = VideoMode::from_wfd(value)?;
                            if mode.is_some_and(|old| old != selected) {
                                bail!(
                                    "The phone changed video mode; reconnect to apply the new mode"
                                );
                            }
                            mode = Some(selected);
                            *state.mode.lock().unwrap() = mode;
                            state.log(format!(
                                "Phone selected {}x{} / {} FPS",
                                selected.width, selected.height, selected.fps
                            ));
                            if let Some((rtp, rtcp)) = udp.take() {
                                video_thread = Some(video_worker(
                                    state.clone(),
                                    rtp,
                                    rtcp,
                                    remote,
                                    selected,
                                    life.clone(),
                                    recover.clone(),
                                ));
                            }
                        }
                        if let Some(value) = parameters.get("wfd_uibc_capability") {
                            uibc = value.clone();
                        }
                        if let Some(value) = parameters.get("wfd_presentation_url") {
                            url = value
                                .split_whitespace()
                                .next()
                                .context("Empty phone presentation URL")?
                                .to_owned();
                        }
                        write(
                            &mut stream,
                            protocol::rtsp("RTSP/1.0 200 OK", received, "", ""),
                        )?;
                        match parameters.get("wfd_trigger_method").map(String::as_str) {
                            Some("SETUP")
                                if setup_sequence.is_none()
                                    && play_sequence.is_none()
                                    && !playing =>
                            {
                                sequence += 1;
                                setup_sequence = Some(sequence);
                                state.log("Requesting Miracast SETUP");
                                let transport = format!(
                                    "Transport: RTP/AVP/UDP;unicast;client_port={rtp_port}-{}\r\n",
                                    rtp_port + 1
                                );
                                write(
                                    &mut stream,
                                    protocol::rtsp(
                                        &format!("SETUP {url} RTSP/1.0"),
                                        sequence,
                                        "",
                                        &transport,
                                    ),
                                )?;
                            }
                            Some("TEARDOWN") => return Ok(()),
                            _ => {}
                        }
                    }
                    "TEARDOWN" => {
                        write(
                            &mut stream,
                            protocol::rtsp("RTSP/1.0 200 OK", received, "", ""),
                        )?;
                        return Ok(());
                    }
                    _ => write(
                        &mut stream,
                        protocol::rtsp("RTSP/1.0 405 Method Not Allowed", received, "", ""),
                    )?,
                }
            }
        }
        Ok(())
    })();
    life.store(false, Ordering::Release);
    state.end_input();
    let _ = stream.shutdown(Shutdown::Both);
    if let Some(worker) = input_thread {
        if worker.join().is_err() {
            state.log("Input worker stopped unexpectedly");
        }
    }
    if let Some(worker) = video_thread {
        match worker.join() {
            Ok(Ok(())) => {}
            Ok(Err(error)) => return Err(error),
            Err(_) => bail!("Windows video worker stopped unexpectedly"),
        }
    }
    result
}

fn video_worker(
    state: Arc<AppState>,
    rtp: UdpSocket,
    rtcp: UdpSocket,
    remote: IpAddr,
    mode: VideoMode,
    life: Arc<AtomicBool>,
    recover: Arc<AtomicBool>,
) -> thread::JoinHandle<Result<()>> {
    thread::spawn(move || {
        let mut received = 0u64;
        let mut lost = 0u64;
        let mut pictures = 0u64;
        let result = (|| -> Result<()> {
            let _apartment = Apartment::new()?;
            let window = HWND(state.video_hwnd.load(Ordering::Acquire) as *mut _);
            let mut video = NativeVideo::new(window, mode)?;
            *state.backend.lock().unwrap() = if video.hardware {
                "Windows H.264 / DXGI / Direct3D 11"
            } else {
                "Windows H.264 / CPU upload / Direct3D 11"
            }
            .into();
            let mut demux = TransportStream::default();
            let mut reorder = RtpReorder::default();
            let mut packet = [0u8; 65536];
            let started = Instant::now();
            while life.load(Ordering::Acquire) && !stopping(&state) {
                let batch = match rtp.recv_from(&mut packet) {
                    Ok((length, peer)) if peer.ip() == remote => {
                        let Some((source, sequence, payload)) =
                            protocol::rtp_payload(&packet[..length])
                        else {
                            continue;
                        };
                        received += 1;
                        if received == 1 {
                            state.log("First video RTP packet received");
                        }
                        reorder.push(
                            source,
                            sequence,
                            payload,
                            started.elapsed().as_millis() as u64,
                        )
                    }
                    Ok(_) => continue,
                    Err(error)
                        if matches!(
                            error.kind(),
                            std::io::ErrorKind::WouldBlock | std::io::ErrorKind::TimedOut
                        ) =>
                    {
                        reorder.flush(started.elapsed().as_millis() as u64)
                    }
                    Err(error) => return Err(error.into()),
                };
                if batch.1 > 0 {
                    if lost == 0 {
                        state.log("Video packet loss detected; requesting a fresh picture");
                    }
                    lost += u64::from(batch.1);
                    demux.discard();
                    recover.store(true, Ordering::Release);
                }
                for payload in batch.0 {
                    for picture in demux.push(&payload)? {
                        pictures += 1;
                        let count = video.push(&picture.bytes, picture.discontinuity)?;
                        state.frames.store(count, Ordering::Release);
                    }
                }
                let mut control = [0u8; 1500];
                for _ in 0..32 {
                    if rtcp.recv_from(&mut control).is_err() {
                        break;
                    }
                }
            }
            Ok(())
        })();
        if let Err(error) = &result {
            state.log(format!("Native video failed: {error:#}"));
            life.store(false, Ordering::Release);
        }
        state.log(format!(
            "Video stopped: {received} valid RTP packets, {lost} missing, {pictures} complete PES, {} pictures presented",
            state.frames.load(Ordering::Acquire)
        ));
        result
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use windows::Win32::Foundation::{E_ACCESSDENIED, S_OK};
    use WifiDirectMode::{Negotiated, PcHosted};

    #[test]
    fn pending_windows_request_can_be_cancelled_and_late_replies_are_discarded() {
        let state = AppState::for_test();
        let (reply, request) = mpsc::sync_channel(1);
        let worker = thread::spawn({
            let state = state.clone();
            move || {
                Invitation {
                    received: Instant::now(),
                    request,
                }
                .acquire(&state)
            }
        });
        let deadline = Instant::now() + Duration::from_secs(3);
        while !matches!(*state.phase.lock().unwrap(), Phase::Connecting(None)) {
            assert!(Instant::now() < deadline, "invitation did not reach the UI");
            thread::yield_now();
        }
        assert!(state.session_active.load(Ordering::Acquire));
        state.disconnect.store(true, Ordering::Release);
        assert!(worker
            .join()
            .unwrap()
            .unwrap_err()
            .to_string()
            .contains("cancelled"));
        assert!(reply
            .send(Err(windows::core::Error::from_hresult(E_FAIL)))
            .is_err());
    }

    #[test]
    fn acquisition_counts_against_the_wireless_connection_deadline() {
        let state = AppState::for_test();
        let (_reply, request) = mpsc::sync_channel(1);
        let invitation = Invitation {
            received: Instant::now() - WIFI_DIRECT_TIMEOUT,
            request,
        };
        let error = invitation.acquire(&state).unwrap_err();
        assert!(matches!(
            error.downcast_ref(),
            Some(WifiDirectFailure::TimedOut)
        ));
    }

    #[test]
    fn switching_modes_never_takes_over_an_incoming_or_active_cast() {
        let state = AppState::for_test();
        assert!(!state.request_mode_switch());
        state.set_phase(Phase::Ready);
        assert!(state.request_mode_switch());
        assert!(!state.request_mode_switch());
        state.set_phase(Phase::Connecting(None));
        assert!(!state.request_mode_switch());
        state.set_phase(Phase::ReadyToRetry);
        state.session_active.store(true, Ordering::Release);
        assert!(!state.request_mode_switch());
        state.session_active.store(false, Ordering::Release);
        assert!(state.request_mode_switch());
    }

    #[test]
    fn repeated_targeted_discovery_failures_keep_the_hosted_group_available() {
        let discovery = ERROR_DEVICE_ENUMERATION_ERROR.to_hresult();
        let error = pairing_error(AsyncStatus::Error, discovery, S_OK);
        assert!(error.to_string().contains("status 3, error 0x80070288"));
        assert_eq!(
            retry_action(Negotiated, Negotiated, &error),
            Some(Retry::Publish(PcHosted))
        );
        assert_eq!(
            retry_action(PcHosted, Negotiated, &error),
            Some(Retry::KeepGroup)
        );
    }

    #[test]
    fn rejected_hosting_restores_negotiation_without_forcing_other_adapters() {
        let error = pairing_error(AsyncStatus::Error, S_OK, E_INVALIDARG);
        assert_eq!(
            retry_action(PcHosted, PcHosted, &error),
            Some(Retry::Publish(Negotiated))
        );
        assert_eq!(retry_action(Negotiated, Negotiated, &error), None);
        let timeout = WifiDirectFailure::TimedOut.into();
        assert_eq!(
            retry_action(PcHosted, Negotiated, &timeout),
            Some(Retry::Publish(Negotiated))
        );
        assert_eq!(
            retry_action(PcHosted, PcHosted, &timeout),
            Some(Retry::Publish(PcHosted))
        );
    }

    #[test]
    fn cancellation_permissions_and_later_session_errors_never_change_roles() {
        let not_found = ERROR_NOT_FOUND.to_hresult();
        for error in [
            pairing_error(AsyncStatus::Canceled, not_found, S_OK),
            WifiDirectFailure::Start(E_ACCESSDENIED).into(),
            windows::core::Error::from_hresult(not_found).into(),
            anyhow::anyhow!("The phone did not start a Miracast session"),
        ] {
            assert_eq!(retry_action(Negotiated, Negotiated, &error), None);
            assert_eq!(retry_action(PcHosted, PcHosted, &error), None);
        }
    }

    #[test]
    fn silent_rtsp_peer_does_not_hold_a_disconnected_wifi_link_open() {
        let state = AppState::for_test();
        let local = IpAddr::V4(std::net::Ipv4Addr::LOCALHOST);
        let listener = TcpListener::bind((local, 0)).unwrap();
        let stream = TcpStream::connect(listener.local_addr().unwrap()).unwrap();
        let (_peer, _) = listener.accept().unwrap();
        let error = session(&state, stream, local, local, || true).unwrap_err();
        assert!(matches!(
            error.downcast_ref(),
            Some(WifiDirectFailure::LinkLost)
        ));
    }

    #[test]
    fn confirmed_link_loss_restarts_the_working_role_not_the_failed_one() {
        let socket = std::io::Error::from_raw_os_error(10053);
        let error = anyhow::Error::new(socket).context(WifiDirectFailure::LinkLost);
        assert_eq!(
            retry_action(PcHosted, PcHosted, &error),
            Some(Retry::Publish(PcHosted))
        );
        assert_eq!(
            retry_action(Negotiated, Negotiated, &error),
            Some(Retry::Publish(Negotiated))
        );
    }

    #[test]
    fn restart_only_after_join_and_never_replay_the_old_request() {
        let lookup = pairing_error(
            AsyncStatus::Error,
            ERROR_DEVICE_ENUMERATION_ERROR.to_hresult(),
            S_OK,
        );
        assert!(matches!(
            after_request(PcHosted, PcHosted, false, false, Some(&lookup)),
            (None, Phase::ReadyToRetry)
        ));
        assert!(matches!(
            after_request(PcHosted, PcHosted, true, false, None),
            (Some(PcHosted), Phase::Ready)
        ));
        assert!(matches!(
            after_request(Negotiated, Negotiated, false, true, Some(&lookup)),
            (None, Phase::Ready)
        ));
        assert!(matches!(
            after_request(Negotiated, Negotiated, true, true, None),
            (Some(Negotiated), Phase::Ready)
        ));
        let startup = anyhow::anyhow!("Miracast setup timed out");
        assert!(matches!(
            after_request(PcHosted, PcHosted, true, false, Some(&startup)),
            (Some(PcHosted), Phase::Error(_))
        ));
    }

    #[test]
    fn healthy_start_and_an_idle_desktop_do_not_provoke_extra_keyframes() {
        let mut recovery = PictureRecovery::default();
        assert!(!recovery.needs_keyframe(Duration::ZERO, 0, false));
        assert!(!recovery.needs_keyframe(Duration::from_millis(500), 1, false));
        assert!(!recovery.needs_keyframe(Duration::from_secs(10), 1, false));
    }

    #[test]
    fn a_lost_refresh_gets_bounded_retries_until_a_picture_arrives() {
        let mut recovery = PictureRecovery::default();
        assert!(recovery.needs_keyframe(Duration::from_millis(500), 0, false));
        assert!(!recovery.needs_keyframe(Duration::from_secs(1), 0, false));
        assert!(recovery.needs_keyframe(Duration::from_millis(1500), 0, false));
        assert!(recovery.needs_keyframe(Duration::from_millis(2500), 0, false));
        assert!(!recovery.needs_keyframe(Duration::from_secs(4), 0, false));
        assert!(recovery.needs_keyframe(Duration::from_secs(5), 12, true));
        assert!(!recovery.needs_keyframe(Duration::from_millis(5100), 12, true));
        assert!(recovery.needs_keyframe(Duration::from_secs(6), 12, false));
        assert!(!recovery.needs_keyframe(Duration::from_secs(7), 13, false));
    }

    #[test]
    fn negotiation_times_out_even_if_video_started_early() {
        assert!(
            check_session_start(RTSP_START_TIMEOUT - Duration::from_millis(1), false, false)
                .is_ok()
        );
        assert!(check_session_start(RTSP_START_TIMEOUT, false, true).is_err());
    }

    #[test]
    fn late_input_setup_has_only_the_remaining_negotiation_time() {
        let remaining = Duration::from_millis(100);
        assert_eq!(
            negotiation_time_left(RTSP_START_TIMEOUT - remaining).unwrap(),
            remaining
        );
        assert!(negotiation_time_left(RTSP_START_TIMEOUT).is_err());
    }

    #[test]
    fn input_timeout_does_not_stop_playback() {
        let state = AppState::for_test();
        let life = Arc::new(AtomicBool::new(true));
        let local = IpAddr::V4(std::net::Ipv4Addr::LOCALHOST);
        let listener = TcpListener::bind((local, 0)).unwrap();
        let worker = input_worker(
            state.clone(),
            life.clone(),
            local,
            listener.local_addr().unwrap(),
            Instant::now() - RTSP_START_TIMEOUT,
        );
        worker.join().unwrap();
        assert!(life.load(Ordering::Acquire));
        assert!(!stopping(&state));
        assert!(matches!(*state.input.lock().unwrap(), PhoneInput::Offline));
    }

    #[test]
    fn failed_input_queue_releases_the_channel_not_the_cast() {
        let state = AppState::for_test();
        let listener = TcpListener::bind((std::net::Ipv4Addr::LOCALHOST, 0)).unwrap();
        let socket = TcpStream::connect(listener.local_addr().unwrap()).unwrap();
        let (mut peer, _) = listener.accept().unwrap();
        peer.set_read_timeout(Some(Duration::from_secs(1))).unwrap();
        let (sender, receiver) = mpsc::sync_channel(1);
        *state.input.lock().unwrap() = PhoneInput::Ready {
            sender,
            interrupt: socket,
        };
        drop(receiver);
        state.release_keys();
        assert!(matches!(*state.input.lock().unwrap(), PhoneInput::Offline));
        assert!(!stopping(&state));
        assert_eq!(peer.read(&mut [0u8]).unwrap(), 0);
    }

    #[test]
    fn first_picture_has_a_separate_deadline() {
        assert!(check_session_start(
            FIRST_PICTURE_TIMEOUT - Duration::from_millis(1),
            true,
            false
        )
        .is_ok());
        assert!(check_session_start(FIRST_PICTURE_TIMEOUT, true, false).is_err());
        assert!(check_session_start(Duration::from_secs(60), true, true).is_ok());
    }
}
