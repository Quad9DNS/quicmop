use std::{
    collections::HashSet,
    net::IpAddr,
    pin::Pin,
    time::{Duration, Instant},
};

use netlink_packet_core::{
    NLM_F_DUMP, NLM_F_REQUEST, NetlinkHeader, NetlinkMessage, NetlinkPayload,
};
use netlink_packet_route::{
    AddressFamily, RouteNetlinkMessage,
    address::{AddressAttribute, AddressMessage},
};
use netlink_packet_sock_diag::{
    AF_INET, AF_INET6, IPPROTO_TCP, SockDiagMessage, TCP_ESTABLISHED, TCP_LISTEN,
    inet::{ExtensionFlags, InetRequest, SocketId, StateFlags, nlas::Nla},
};
use netlink_sys::{
    Socket,
    protocols::{NETLINK_ROUTE, NETLINK_SOCK_DIAG},
};
use quicmop_proto::{Metrics, SocketMetrics, proto::AgentMetricsRequest};
use tokio_stream::Stream;

enum IpVersion {
    V4,
    V6,
}

impl IpVersion {
    fn build_request(&self) -> SockDiagMessage {
        SockDiagMessage::InetRequest(InetRequest {
            family: match self {
                IpVersion::V4 => AF_INET,
                IpVersion::V6 => AF_INET6,
            },
            protocol: IPPROTO_TCP,
            extensions: ExtensionFlags::INFO,
            states: StateFlags::ESTABLISHED | StateFlags::LISTEN,
            socket_id: match self {
                IpVersion::V4 => SocketId::new_v4(),
                IpVersion::V6 => SocketId::new_v6(),
            },
        })
    }
}

struct NetlinkTcpInfoRequest {
    ip_version: IpVersion,
}

impl NetlinkTcpInfoRequest {
    fn new_v4() -> Self {
        Self {
            ip_version: IpVersion::V4,
        }
    }

    fn new_v6() -> Self {
        Self {
            ip_version: IpVersion::V6,
        }
    }

    fn request_on_socket(&self, socket: &Socket) -> Result<usize, Box<dyn std::error::Error>> {
        // Build request
        let mut nl_hdr = NetlinkHeader::default();
        nl_hdr.flags = NLM_F_REQUEST | NLM_F_DUMP;
        let mut nl_msg = NetlinkMessage::new(nl_hdr, self.ip_version.build_request().into());
        nl_msg.finalize();

        // Send request
        let mut buf = vec![0; nl_msg.header.length as usize];
        nl_msg.serialize(&mut buf);
        Ok(socket.send(&buf[..], 0)?)
    }
}

struct NetlinkRouteRequest;

impl NetlinkRouteRequest {
    fn request_on_socket(&self, socket: &Socket) -> Result<usize, Box<dyn std::error::Error>> {
        // Build request
        let mut nl_hdr = NetlinkHeader::default();
        nl_hdr.flags = NLM_F_REQUEST | NLM_F_DUMP;
        let mut nl_msg = NetlinkMessage::new(
            nl_hdr,
            RouteNetlinkMessage::GetAddress(AddressMessage::default()).into(),
        );
        nl_msg.finalize();

        // Send request
        let mut buf = vec![0; nl_msg.header.length as usize];
        nl_msg.serialize(&mut buf);
        Ok(socket.send(&buf[..], 0)?)
    }
}

/// Value of `tcpi_min_rtt` for connections which have no RTT sample yet.
const NO_RTT_SAMPLE: u32 = u32::MAX;

/// Checks if a connection was active since the previous load.
///
/// The kernel reports `tcpi_last_*` as the number of milliseconds since the last packet of each
/// kind, so smaller values mean more recent activity.
fn active_since(idle_ms: [u32; 3], since_last_load: Option<Duration>) -> bool {
    let idle = Duration::from_millis(idle_ms.into_iter().min().unwrap_or(0).into());
    since_last_load.is_none_or(|elapsed| idle <= elapsed)
}

struct NetlinkSingleTypeLoader {
    request: NetlinkTcpInfoRequest,
    last_load: Option<Instant>,
    hostname: String,
}

impl NetlinkSingleTypeLoader {
    fn new_v4(hostname: String) -> Self {
        Self {
            request: NetlinkTcpInfoRequest::new_v4(),
            last_load: None,
            hostname,
        }
    }

    fn new_v6(hostname: String) -> Self {
        Self {
            request: NetlinkTcpInfoRequest::new_v6(),
            last_load: None,
            hostname,
        }
    }

    pub fn load(
        &mut self,
        socket: &Socket,
        local_ips: &HashSet<IpAddr>,
    ) -> Result<AgentMetricsRequest, Box<dyn std::error::Error>> {
        let since_last_load = self.last_load.replace(Instant::now()).map(|t| t.elapsed());
        self.request.request_on_socket(socket)?;

        // Receive responses
        let mut recv_buf = vec![0; 4096];
        let mut offset = 0;

        // Local ports with a listening socket, used to tell incoming and outgoing connections apart
        let mut listening_ports: HashSet<u16> = HashSet::default();
        let mut connections: Vec<(u16, SocketMetrics)> = Vec::default();

        'outer: while let Ok(size) = socket.recv(&mut &mut recv_buf[..], 0) {
            if size == 0 {
                break;
            }
            loop {
                let bytes = &recv_buf[offset..];
                let packet = <NetlinkMessage<SockDiagMessage>>::deserialize(bytes).unwrap();

                match packet.payload {
                    NetlinkPayload::InnerMessage(SockDiagMessage::InetResponse(resp)) => {
                        // In sock_diag responses "source" is always the local end of the socket.
                        // IPv4 clients of dual-stack sockets have IPv4-mapped IPv6 addresses.
                        let id = &resp.header.socket_id;
                        let server = id.source_address.to_canonical();
                        let client = id.destination_address.to_canonical();
                        if resp.header.state == TCP_LISTEN {
                            listening_ports.insert(id.source_port);
                        } else if resp.header.state == TCP_ESTABLISHED
                            && !client.is_loopback()
                            && !local_ips.contains(&client)
                        {
                            for attr in &resp.nlas {
                                if let Nla::TcpInfo(info) = attr
                                    && info.min_rtt != NO_RTT_SAMPLE
                                    && active_since(
                                        [
                                            info.last_data_sent,
                                            info.last_data_recv,
                                            info.last_ack_recv,
                                        ],
                                        since_last_load,
                                    )
                                {
                                    connections.push((
                                        id.source_port,
                                        SocketMetrics {
                                            src: client,
                                            dst: server,
                                            metrics: Metrics {
                                                min_rtt_us: info.min_rtt as u64,
                                            },
                                            latency_type: "TCP".to_string(),
                                            host: self.hostname.clone(),
                                        },
                                    ));
                                }
                            }
                        }
                    }

                    NetlinkPayload::Done(_) => {
                        break 'outer;
                    }
                    NetlinkPayload::Error(e) => {
                        eprintln!("Netlink error: {:?}", e);
                        break;
                    }

                    _ => {}
                }

                offset += packet.header.length as usize;

                if offset == size || packet.header.length == 0 {
                    offset = 0;
                    break;
                }
            }
        }

        Ok(AgentMetricsRequest {
            metrics: connections
                .into_iter()
                // Ignore outgoing connections
                .filter(|(port, _)| listening_ports.contains(port))
                .map(|(_, metrics)| metrics.into())
                .collect(),
        })
    }
}

pub struct NetlinkLoader {
    v4_loader: NetlinkSingleTypeLoader,
    v6_loader: NetlinkSingleTypeLoader,
    interval: Duration,
}

type MetricsStream = Pin<Box<dyn Stream<Item = AgentMetricsRequest> + Send>>;

impl NetlinkLoader {
    pub fn new(interval: Duration, hostname: String) -> Self {
        Self {
            v4_loader: NetlinkSingleTypeLoader::new_v4(hostname.clone()),
            v6_loader: NetlinkSingleTypeLoader::new_v6(hostname),
            interval,
        }
    }

    pub fn start_loading(mut self) -> Result<MetricsStream, Box<dyn std::error::Error>> {
        // Create NETLINK_ROUTE socket for local ip
        let mut socket = Socket::new(NETLINK_ROUTE)?;
        socket.bind_auto()?;

        let mut local_ips: HashSet<IpAddr> = HashSet::default();
        let request = NetlinkRouteRequest;
        request.request_on_socket(&socket)?;

        // Receive responses
        let mut recv_buf = vec![0; 4096];
        let mut offset = 0;

        'outer: while let Ok(size) = socket.recv(&mut &mut recv_buf[..], 0) {
            if size == 0 {
                break;
            }
            loop {
                let bytes = &recv_buf[offset..];
                let packet = <NetlinkMessage<RouteNetlinkMessage>>::deserialize(bytes).unwrap();

                match packet.payload {
                    NetlinkPayload::InnerMessage(RouteNetlinkMessage::NewAddress(resp))
                        if (resp.header.family == AddressFamily::Inet
                            || resp.header.family == AddressFamily::Inet6) =>
                    {
                        for attr in resp.attributes {
                            if let AddressAttribute::Address(addr) = attr {
                                local_ips.insert(addr);
                            }
                        }
                    }

                    NetlinkPayload::Done(_) => {
                        break 'outer;
                    }
                    NetlinkPayload::Error(e) => {
                        eprintln!("Netlink error: {:?}", e);
                        break;
                    }

                    _ => {}
                }

                offset += packet.header.length as usize;

                if offset == size || packet.header.length == 0 {
                    offset = 0;
                    break;
                }
            }
        }

        // Create NETLINK_SOCK_DIAG socket
        let mut socket = Socket::new(NETLINK_SOCK_DIAG)?;
        socket.bind_auto()?;

        Ok(Box::pin(async_stream::stream! {
            loop {
                let mut request = AgentMetricsRequest {
                    metrics: Vec::default(),
                };

                match self.v4_loader.load(&socket, &local_ips) {
                    Ok(mut req) => {
                        request.metrics.append(&mut req.metrics);
                    }
                    Err(_) => {
                        println!("Error!");
                    }
                }
                match self.v6_loader.load(&socket, &local_ips) {
                    Ok(mut req) => {
                        request.metrics.append(&mut req.metrics);
                    }
                    Err(_) => {
                        println!("Error!");
                    }
                }

                yield request;
                tokio::time::sleep(self.interval).await;
            }
        }))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn first_load_reports_all_connections() {
        assert!(active_since([u32::MAX, 60_000, 60_000], None));
    }

    #[test]
    fn recent_activity_of_any_kind_is_reported() {
        let interval = Some(Duration::from_secs(5));
        assert!(active_since([100, 60_000, 60_000], interval));
        assert!(active_since([60_000, 100, 60_000], interval));
        assert!(active_since([60_000, 60_000, 5_000], interval));
    }

    #[test]
    fn idle_connections_are_not_reported_again() {
        let interval = Some(Duration::from_secs(5));
        assert!(!active_since([5_001, 60_000, 60_000], interval));
    }
}
