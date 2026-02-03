use embassy_executor::Spawner;
use embassy_net::{IpAddress, Stack, dns::DnsQueryType, tcp::TcpSocket};
use embassy_sync::channel::Channel;
use embassy_time::{Duration, Instant, Timer};
#[cfg(feature = "log")]
use esp_println::println;
use heapless::String;
use myrtio_mqtt::{
    client::{MqttClient, MqttOptions},
    runtime::{MqttModule, MqttRuntime, PublishRequestChannel},
    transport::TcpTransport,
};

use crate::{
    config::{self, MqttConfig},
    mk_static,
};

const MQTT_OUTBOX_DEPTH: usize = 4;
const MQTT_MAX_TOPICS: usize = 8;
const MQTT_BUF_SIZE: usize = 2048;
const MQTT_CONNECTING_TIMEOUT: Duration = Duration::from_secs(15);
const MQTT_KEEP_ALIVE: Duration = Duration::from_secs(15);
const MQTT_RECONNECT_MIN_SECS: u64 = 3;
const MQTT_RECONNECT_MAX_SECS: u64 = 30;
const MQTT_RECONNECT_RESET_AFTER_SECS: u64 = 60;
// Must be higher than keep-alive to avoid spurious timeouts in poll()
const MQTT_SOCKET_TIMEOUT: Duration = Duration::from_secs(60);

static PUBLISH_CHANNEL: PublishRequestChannel<'static, MQTT_OUTBOX_DEPTH> =
    Channel::new();

pub fn start_mqtt_client(
    spawner: Spawner,
    stack: Stack<'static>,
    module: &'static mut dyn MqttModule,
    mqtt_config: MqttConfig,
) {
    spawner
        .spawn(mqtt_client_task(stack, module, mqtt_config))
        .ok();
}

/// MQTT runtime task that accepts any module implementing `MqttModule`.
#[embassy_executor::task]
pub async fn mqtt_client_task(
    stack: Stack<'static>,
    module: &'static mut dyn MqttModule,
    mqtt_config: MqttConfig,
) {
    #[cfg(feature = "log")]
    println!("mqtt: starting runtime task");
    let mut rx_buffer = [0u8; 1024];
    let mut tx_buffer = [0u8; 1024];
    let device_id = mk_static!(String<32>, config::device_id());
    #[cfg(feature = "log")]
    println!("mqtt: device id: {}", device_id);
    let mut retry_count: u32 = 0;
    let mut connect_attempts: u32 = 0;
    let mut runtime_errors: u32 = 0;
    loop {
        connect_attempts = connect_attempts.wrapping_add(1);
        #[cfg(feature = "log")]
        println!("mqtt: connect attempt {}", connect_attempts);
        let started_at = Instant::now();
        let result = run_mqtt_client(
            stack,
            module,
            &mqtt_config,
            device_id,
            &mut rx_buffer,
            &mut tx_buffer,
        )
        .await
        ;
        if result.is_err() {
            let connected_for = started_at.elapsed();
            runtime_errors = runtime_errors.wrapping_add(1);
            #[cfg(feature = "log")]
            println!(
                "mqtt: runtime error (count={}, connected_for={}s, link_up={}, has_ip={})",
                runtime_errors,
                connected_for.as_secs(),
                stack.is_link_up(),
                stack.config_v4().is_some()
            );
            if connected_for >= Duration::from_secs(MQTT_RECONNECT_RESET_AFTER_SECS) {
                retry_count = 0;
            } else {
                retry_count = retry_count.saturating_add(1);
            }
            let delay_secs = backoff_delay_secs(retry_count);
            #[cfg(feature = "log")]
            println!(
                "mqtt: connection lost, reconnecting in {}s (retry={})...",
                delay_secs, retry_count
            );
            Timer::after(Duration::from_secs(delay_secs)).await;
        } else {
            retry_count = 0;
        }
    }
}

async fn run_mqtt_client(
    stack: Stack<'static>,
    module: &mut dyn MqttModule,
    mqtt_config: &MqttConfig,
    device_id: &'static str,
    rx_buffer: &mut [u8],
    tx_buffer: &mut [u8],
) -> Result<(), ()> {
    wait_for_network_ready(stack).await;
    let mut socket = TcpSocket::new(stack, rx_buffer, tx_buffer);
    socket.set_timeout(Some(MQTT_CONNECTING_TIMEOUT));

    let broker_addr = resolve_host(stack, mqtt_config.host.as_str()).await?;

    #[cfg(feature = "log")]
    println!(
        "mqtt: connecting to broker {:?}:{}...",
        broker_addr, mqtt_config.port
    );

    let connection_result = socket.connect((broker_addr, mqtt_config.port)).await;
    if let Err(_e) = connection_result {
        socket.abort();
        #[cfg(feature = "log")]
        println!("mqtt: TCP connect failed: {:?}", _e);
        return Err(());
    }
    #[cfg(feature = "log")]
    println!("mqtt: TCP socket connected");

    let transport = TcpTransport::new(socket, MQTT_SOCKET_TIMEOUT);
    let mut options = MqttOptions::new(device_id).with_keep_alive(MQTT_KEEP_ALIVE);
    if !mqtt_config.username.is_empty() {
        options = options.with_credentials(
            mqtt_config.username.as_str(),
            mqtt_config.password.as_str(),
        );
    }
    let mqtt: MqttClient<_, MQTT_MAX_TOPICS, MQTT_BUF_SIZE> =
        MqttClient::new(transport, options);

    // Create the runtime with the provided module
    let mut runtime: MqttRuntime<
        '_,
        _,
        &mut dyn MqttModule,
        MQTT_MAX_TOPICS,
        MQTT_BUF_SIZE,
        MQTT_OUTBOX_DEPTH,
    > = MqttRuntime::new(mqtt, module, PUBLISH_CHANNEL.receiver());

    runtime.run().await.map_err(|_e| {
        #[cfg(feature = "log")]
        println!("mqtt: runtime error: {:?}", _e);
    })
}

async fn wait_for_network_ready(stack: Stack<'static>) {
    #[cfg(feature = "log")]
    println!("mqtt: waiting for network link");
    loop {
        if stack.is_link_up() {
            break;
        }
        Timer::after(Duration::from_millis(200)).await;
    }

    #[cfg(feature = "log")]
    println!("mqtt: link is up, waiting for DHCP");
    loop {
        if stack.config_v4().is_some() {
            break;
        }
        Timer::after(Duration::from_millis(200)).await;
    }
    #[cfg(feature = "log")]
    println!("mqtt: DHCP is ready");
}

/// Resolves a hostname to an IP address
async fn resolve_host(stack: Stack<'static>, host: &str) -> Result<IpAddress, ()> {
    if let Ok(ip) = host.parse::<embassy_net::Ipv4Address>() {
        return Ok(IpAddress::Ipv4(ip));
    }

    let Ok(addresses) = stack.dns_query(host, DnsQueryType::A).await else {
        return Err(());
    };

    addresses.first().copied().ok_or(())
}

fn backoff_delay_secs(retry_count: u32) -> u64 {
    if retry_count == 0 {
        return MQTT_RECONNECT_MIN_SECS;
    }
    let shift = retry_count.saturating_sub(1).min(5);
    let secs = MQTT_RECONNECT_MIN_SECS.saturating_mul(1u64 << shift);
    secs.min(MQTT_RECONNECT_MAX_SECS)
}
