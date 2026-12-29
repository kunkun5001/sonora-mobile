use std::time::Duration;

use gpui::{App, Context, Entity, EventEmitter, Task};

use logic::library::Shelf;
use logic::session::{PATIENCE, PROBE};

use crate::session::Session;
use crate::{AppSettings, Io, Sonora};

/// Raised when the network came back, so a screen that gave up can load again.
pub struct Reconnected;

/// Whether the app can reach the network at all, as one answer for the whole app rather than
/// one per screen. It goes offline on the first failure that reads as a lost connection and
/// comes back either when something reaches the network or when its own check does. Offline
/// mode reads as a network that is gone for as long as the listener keeps it on.
pub struct Network {
    session: Entity<Session>,
    settings: Entity<AppSettings>,
    io: Io,
    lost: bool,
    /// Whether the listener turned offline mode on.
    offline: bool,
    probe: Option<Task<()>>,
}

impl EventEmitter<Reconnected> for Network {}

impl Network {
    pub fn new(session: Entity<Session>, settings: Entity<AppSettings>, io: Io, cx: &App) -> Self {
        let offline = settings.read(cx).offline_mode();
        Self {
            session,
            settings,
            io,
            lost: false,
            offline,
            probe: None,
        }
    }

    pub fn global(cx: &App) -> Entity<Self> {
        Sonora::global(cx).network.clone()
    }

    /// Whether the network is gone, or offline mode is on. Every screen that needs one asks this
    /// rather than waiting for its own load to fail.
    pub fn lost(cx: &App) -> bool {
        match cx.try_global::<Sonora>() {
            Some(sonora) => {
                let network = sonora.network.read(cx);
                network.lost || network.offline
            }
            None => false,
        }
    }

    /// Whether the listener turned offline mode on, which a screen tells apart from a lost
    /// connection by offering to go online rather than to try again.
    pub fn offline(cx: &App) -> bool {
        cx.try_global::<Sonora>()
            .is_some_and(|sonora| sonora.network.read(cx).offline)
    }

    /// Whether offline mode keeps the lists of `shelf` to what was downloaded. Local files need
    /// no network, so their shelf keeps everything.
    pub fn downloads_only(shelf: Shelf, cx: &App) -> bool {
        !shelf.local() && Self::offline(cx)
    }

    /// Turns offline mode on or off and remembers it for the next launch. Going offline lets go of
    /// the live account. Going online with the network there raises [`Reconnected`], so every
    /// screen and the account load again.
    pub fn set_offline(&mut self, offline: bool, cx: &mut Context<Self>) {
        if self.offline == offline {
            return;
        }
        log::info!(
            "network: offline mode is {}",
            match offline {
                true => "on",
                false => "off",
            }
        );
        self.offline = offline;
        self.settings
            .update(cx, |settings, cx| settings.set_offline_mode(offline, cx));
        cx.notify();
        cx.refresh_windows();
        match offline {
            true => self
                .session
                .update(cx, |session, cx| session.go_offline(cx)),
            false if !self.lost => cx.emit(Reconnected),
            false => {}
        }
    }

    /// Notes a failed call. Only a reason that reads as a lost connection puts the app offline;
    /// anything the provider refused leaves it alone.
    pub fn failed(reason: &str, cx: &mut App) {
        if !music::trouble::offline(reason) {
            return;
        }
        let Some(network) = cx
            .try_global::<Sonora>()
            .map(|sonora| sonora.network.clone())
        else {
            return;
        };
        network.update(cx, |this, cx| {
            if this.lost {
                return;
            }
            log::warn!("network: the connection is gone: {reason}");
            this.lost = true;
            this.watch(cx);
            cx.notify();
            cx.refresh_windows();
        });
    }

    /// Notes that something reached the network, which is the quickest way back online.
    pub fn reached(cx: &mut App) {
        let Some(network) = cx
            .try_global::<Sonora>()
            .map(|sonora| sonora.network.clone())
        else {
            return;
        };
        network.update(cx, |this, cx| this.found(cx));
    }

    fn found(&mut self, cx: &mut Context<Self>) {
        if !self.lost {
            return;
        }
        log::info!("network: the connection is back");
        self.lost = false;
        self.probe = None;
        cx.notify();
        cx.refresh_windows();
        // In offline mode nothing is let back on the network until the listener goes online.
        if !self.offline {
            cx.emit(Reconnected);
        }
    }

    /// Runs the active provider's reachability check until it succeeds.
    fn watch(&mut self, cx: &mut Context<Self>) {
        let io = self.io.clone();

        self.probe = Some(cx.spawn(async move |this, cx| {
            for tried in 0.. {
                let wait = PROBE[tried.min(PROBE.len() - 1)];
                cx.background_executor().timer(wait).await;

                let Ok(probe) = this.update(cx, |this, cx| this.session.read(cx).network_probe())
                else {
                    return;
                };
                let Some(probe) = probe else {
                    continue;
                };
                let reached = io
                    .spawn(async move {
                        matches!(tokio::time::timeout(PATIENCE, probe).await, Ok(true))
                    })
                    .await;
                if matches!(reached, Ok(true)) {
                    this.update(cx, |this, cx| this.found(cx)).ok();
                    return;
                }
            }
        }));
    }
}

/// Whether the connection in use is metered, as mobile data is, so the data
/// saver can lower the stream level and hold back fetching ahead. The answer
/// is cached briefly, since it is asked on position reports while a track
/// plays and the connection kind rarely changes mid-track.
///
/// iOS answers through `SCNetworkReachability`: reachable over WWAN (the
/// cellular interface) counts as metered. That misses an expensive Wi-Fi
/// hotspot, which `NWPathMonitor`'s `isExpensive` would catch; the reachability
/// flags are the synchronous answer available without a monitor task.
///
/// Android has no answer yet: `ConnectivityManager`'s metered check needs a
/// JNI bridge this crate does not have, so it reads as unmetered and the data
/// saver stays inert there until that bridge exists. Every other platform
/// reads as unmetered too.
pub fn metered() -> bool {
    use std::sync::Mutex;
    use std::time::Instant;

    static CACHE: Mutex<Option<(Instant, bool)>> = Mutex::new(None);
    let mut cache = CACHE
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner());
    if let Some((at, answer)) = *cache
        && at.elapsed() < Duration::from_secs(30)
    {
        return answer;
    }
    let answer = metered_now();
    *cache = Some((Instant::now(), answer));
    answer
}

#[cfg(target_os = "ios")]
fn metered_now() -> bool {
    use std::ffi::c_void;

    #[link(name = "SystemConfiguration", kind = "framework")]
    unsafe extern "C" {
        fn SCNetworkReachabilityCreateWithAddress(
            allocator: *const c_void,
            address: *const SockaddrIn,
        ) -> *mut c_void;
        fn SCNetworkReachabilityGetFlags(target: *const c_void, flags: *mut u32) -> bool;
        fn CFRelease(cf: *const c_void);
    }

    #[repr(C)]
    struct SockaddrIn {
        sin_len: u8,
        sin_family: u8,
        sin_port: u16,
        sin_addr: u32,
        sin_zero: [u8; 8],
    }

    // kSCNetworkReachabilityFlagsReachable and ...IsWWAN (iOS only).
    const REACHABLE: u32 = 1 << 1;
    const IS_WWAN: u32 = 1 << 18;

    // The zero address asks about the default route, whichever interface
    // carries it, rather than about one host.
    let address = SockaddrIn {
        sin_len: size_of::<SockaddrIn>() as u8,
        sin_family: 2, // AF_INET
        sin_port: 0,
        sin_addr: 0,
        sin_zero: [0; 8],
    };
    // SAFETY: the address outlives the create call, the flags pointer is a
    // live local, and the reachability object is released on every path that
    // created one.
    unsafe {
        let target = SCNetworkReachabilityCreateWithAddress(std::ptr::null(), &address);
        if target.is_null() {
            return false;
        }
        let mut flags = 0u32;
        let answered = SCNetworkReachabilityGetFlags(target, &mut flags);
        CFRelease(target);
        answered && flags & REACHABLE != 0 && flags & IS_WWAN != 0
    }
}

#[cfg(not(target_os = "ios"))]
fn metered_now() -> bool {
    false
}
