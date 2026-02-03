use embassy_executor::Spawner;
use embassy_futures::select::{select, Either};
use embassy_net::{DhcpConfig, Runner, Stack, StackResources};
use embassy_time::{Duration, Instant, Timer};
use esp_hal::peripherals::WIFI;
#[cfg(feature = "log")]
use esp_println::println;
use esp_radio::wifi::{
    AuthMethod,
    ClientConfig,
    Config,
    ModeConfig,
    WifiController,
    WifiDevice,
    WifiEvent,
    WifiStaState,
};
use heapless::String;
use static_cell::make_static;

use super::random::get_seed;

/// Maximum length of the hostname
const MAX_HOSTNAME_LEN: usize = 32;

const MAX_NETWORK_CONNECTIONS: usize = 6;
const WIFI_RECONNECT_MIN_SECS: u64 = 1;
const WIFI_RECONNECT_MAX_SECS: u64 = 30;
const WIFI_RECONNECT_RESET_AFTER_SECS: u64 = 60;
const WIFI_STATUS_LOG_SECS: u64 = 30;

/// Type alias for the hostname
pub type Hostname = heapless::String<MAX_HOSTNAME_LEN>;

/// Start the Wi-Fi STA (Station) mode
///
/// It connects to the `WiFi` network and waits for the connection to be established.
/// If the connection is lost, it tries to reconnect.
pub async fn start_wifi_sta(
    spawner: Spawner,
    wifi_device: WIFI<'static>,
    ssid: String<32>,
    password: String<64>,
    hostname: Hostname,
) -> Stack<'static> {
    let esp_radio_ctrl = &*make_static!(esp_radio::init().unwrap());
    let (controller, interfaces) =
        esp_radio::wifi::new(esp_radio_ctrl, wifi_device, Config::default())
            .unwrap();
    let mut dhcp_config = DhcpConfig::default();
    dhcp_config.hostname = Some(hostname);

    let net_config = embassy_net::Config::dhcpv4(dhcp_config);

    let network_resources =
        make_static!(StackResources::<{ MAX_NETWORK_CONNECTIONS }>::new());
    let (stack, runner) =
        embassy_net::new(interfaces.sta, net_config, network_resources, get_seed());

    spawner
        .spawn(wifi_connection_task(controller, stack, ssid, password))
        .ok();
    spawner.spawn(network_runner_task(runner)).ok();

    wait_for_connection(stack).await;

    stack
}

/// Background task for connecting to the `WiFi` network and reconnecting if needed
#[embassy_executor::task]
pub async fn wifi_connection_task(
    mut controller: WifiController<'static>,
    stack: Stack<'static>,
    ssid: String<32>,
    password: String<64>,
) {
    let mut retry_count: u32 = 0;
    let mut connect_attempts: u32 = 0;
    let mut disconnects: u32 = 0;
    let mut last_connected_at: Option<Instant> = None;

    loop {
        // Wait until we're no longer connected (or emit periodic status)
        if esp_radio::wifi::sta_state() == WifiStaState::Connected {
            let event_fut = controller.wait_for_events(
                WifiEvent::StaDisconnected | WifiEvent::StaBeaconTimeout | WifiEvent::StaStop,
                true,
            );
            let timer_fut = Timer::after(Duration::from_secs(WIFI_STATUS_LOG_SECS));
            match select(event_fut, timer_fut).await {
                Either::First(events) => {
                    if events.contains(WifiEvent::StaBeaconTimeout) {
                        #[cfg(feature = "log")]
                        println!("network: beacon timeout");
                        let _ = controller.disconnect_async().await;
                    }
                }
                Either::Second(()) => {
                    #[cfg(feature = "log")]
                    {
                        println!(
                            "network: status sta_state={:?} link_up={} has_ip={}",
                            esp_radio::wifi::sta_state(),
                            stack.is_link_up(),
                            stack.config_v4().is_some()
                        );
                        match controller.rssi() {
                            Ok(rssi) => println!("network: rssi={} dBm", rssi),
                            Err(_e) => {
                                println!("network: rssi read failed: {:?}", _e)
                            }
                        }
                        if let Some(config) = stack.config_v4() {
                            println!(
                                "network: dhcp config ip={:?} gateway={:?} dns={:?}",
                                config.address, config.gateway, config.dns_servers
                            );
                        }
                    }
                    continue;
                }
            }
            disconnects = disconnects.wrapping_add(1);
            let connected_for = last_connected_at
                .map(|instant| instant.elapsed())
                .unwrap_or_else(|| Duration::from_secs(0));
            if connected_for >= Duration::from_secs(WIFI_RECONNECT_RESET_AFTER_SECS) {
                retry_count = 0;
            }
            last_connected_at = None;
            #[cfg(feature = "log")]
            println!(
                "network: disconnected (count={}, connected_for={}s, retry={}, link_up={}, has_ip={})",
                disconnects,
                connected_for.as_secs(),
                retry_count,
                stack.is_link_up(),
                stack.config_v4().is_some()
            );
            Timer::after(Duration::from_millis(500)).await;
        }
        if !matches!(controller.is_started(), Ok(true)) {
            let client_config = if password.is_empty() {
                ClientConfig::default()
                    .with_ssid(ssid.as_str().into())
                    .with_auth_method(AuthMethod::None)
            } else {
                ClientConfig::default()
                    .with_ssid(ssid.as_str().into())
                    .with_password(password.as_str().into())
            };
            let mode_config = ModeConfig::Client(client_config);
            controller.set_config(&mode_config).unwrap();
            controller.start_async().await.unwrap();
        }

        #[cfg(feature = "log")]
        println!(
            "network: connecting to '{}' (attempt={})",
            ssid.as_str(),
            connect_attempts.wrapping_add(1)
        );
        let connect_started = Instant::now();
        connect_attempts = connect_attempts.wrapping_add(1);
        #[cfg(feature = "log")]
        println!(
            "network: sta_state={:?} link_up={} has_ip={}",
            esp_radio::wifi::sta_state(),
            stack.is_link_up(),
            stack.config_v4().is_some()
        );
        if let Err(_e) = controller.connect_async().await {
            retry_count = retry_count.saturating_add(1);
            let delay_secs = wifi_backoff_delay_secs(retry_count);
            #[cfg(feature = "log")]
            println!(
                "network: error connecting: {:?} (attempt={}, elapsed={}s, retry={}, delay={}s, link_up={}, has_ip={})",
                _e,
                connect_attempts,
                connect_started.elapsed().as_secs(),
                retry_count,
                delay_secs,
                stack.is_link_up(),
                stack.config_v4().is_some()
            );
            Timer::after(Duration::from_secs(delay_secs)).await;
        } else {
            retry_count = 0;
            last_connected_at = Some(Instant::now());
            #[cfg(feature = "log")]
            println!(
                "network: connected (attempt={}, elapsed={}s, link_up={}, has_ip={})",
                connect_attempts,
                connect_started.elapsed().as_secs(),
                stack.is_link_up(),
                stack.config_v4().is_some()
            );
            #[cfg(feature = "log")]
            match controller.rssi() {
                Ok(rssi) => println!("network: rssi={} dBm", rssi),
                Err(_e) => println!("network: rssi read failed: {:?}", _e),
            }
            #[cfg(feature = "log")]
            if let Some(config) = stack.config_v4() {
                println!(
                    "network: dhcp config ip={:?} gateway={:?} dns={:?}",
                    config.address, config.gateway, config.dns_servers
                );
            } else {
                println!("network: dhcp config not ready yet");
            }
        }
    }
}

/// Background task for running the network stack
#[embassy_executor::task]
pub async fn network_runner_task(mut runner: Runner<'static, WifiDevice<'static>>) {
    runner.run().await;
}

/// Wait for full network connectivity (link + IP address)
/// Returns the obtained IPv4 configuration
async fn wait_for_connection(stack: Stack<'_>) -> embassy_net::StaticConfigV4 {
    // Wait for the network link to become active
    loop {
        if stack.is_link_up() {
            break;
        }
        Timer::after(Duration::from_millis(100)).await;
    }

    // Wait for the network stack to obtain an IPv4 address via DHCP
    loop {
        if let Some(config) = stack.config_v4() {
            return config;
        }
        Timer::after(Duration::from_millis(100)).await;
    }
}

fn wifi_backoff_delay_secs(retry_count: u32) -> u64 {
    if retry_count == 0 {
        return WIFI_RECONNECT_MIN_SECS;
    }
    let shift = retry_count.saturating_sub(1).min(5);
    let secs = WIFI_RECONNECT_MIN_SECS.saturating_mul(1u64 << shift);
    secs.min(WIFI_RECONNECT_MAX_SECS)
}
