//! Neptune-X用のプラットフォーム非依存・仮想ゲートウェイ（ARP / ICMP Ping / DHCP）。
//!
//! ブラウザやオフライン環境でも、外部リレーなしでX68000のTCP/IPスタック
//! （Human68k `NE.SYS` や NetBSD/x68k `ne0` 等）の基本疎通とIP自動取得を
//! 検証できるようにする。

const ETHERTYPE_IPV4: u16 = 0x0800;
const ETHERTYPE_ARP: u16 = 0x0806;

const IP_PROTO_ICMP: u8 = 1;
const IP_PROTO_UDP: u8 = 17;

/// 仮想ゲートウェイの固定MACアドレス。
pub(crate) const GATEWAY_MAC: [u8; 6] = [0x52, 0x54, 0x00, 0x12, 0x35, 0x02];
/// 仮想ゲートウェイのIPv4アドレス (`10.0.2.2`)。
pub(crate) const GATEWAY_IP: [u8; 4] = [10, 0, 2, 2];
/// 仮想DNSのIPv4アドレス (`10.0.2.3`)。
pub(crate) const DNS_IP: [u8; 4] = [10, 0, 2, 3];
/// DHCPでX68000へ払い出す既定IPv4アドレス (`10.0.2.15`)。
pub(crate) const GUEST_IP: [u8; 4] = [10, 0, 2, 15];
/// サブネットマスク (`255.255.255.0`)。
const SUBNET_MASK: [u8; 4] = [255, 255, 255, 0];

const DHCP_MAGIC_COOKIE: [u8; 4] = [99, 130, 83, 99];

/// ゲストから送信されたEthernetフレームを検査し、仮想ゲートウェイが応答すべき
/// フレームがあれば生成して返す。
pub(crate) fn handle_tx_frame(frame: &[u8]) -> Option<Vec<u8>> {
    if frame.len() < 14 {
        return None;
    }
    let ethertype = u16::from_be_bytes([frame[12], frame[13]]);
    let payload = &frame[14..];
    match ethertype {
        ETHERTYPE_ARP => handle_arp(payload),
        ETHERTYPE_IPV4 => handle_ipv4(&frame[6..12], payload),
        _ => None,
    }
}

/// 仮想ゲートウェイ/DNS宛のARP要求へ応答する。
fn handle_arp(payload: &[u8]) -> Option<Vec<u8>> {
    if payload.len() < 28 {
        return None;
    }
    let htype = u16::from_be_bytes([payload[0], payload[1]]);
    let ptype = u16::from_be_bytes([payload[2], payload[3]]);
    let hlen = payload[4];
    let plen = payload[5];
    let oper = u16::from_be_bytes([payload[6], payload[7]]);
    if htype != 1 || ptype != ETHERTYPE_IPV4 || hlen != 6 || plen != 4 || oper != 1 {
        return None;
    }
    let sender_mac = &payload[8..14];
    let sender_ip = &payload[14..18];
    let target_ip = &payload[24..28];
    if target_ip != GATEWAY_IP && target_ip != DNS_IP {
        return None;
    }

    let mut reply = Vec::with_capacity(42);
    reply.extend_from_slice(sender_mac);
    reply.extend_from_slice(&GATEWAY_MAC);
    reply.extend_from_slice(&ETHERTYPE_ARP.to_be_bytes());
    reply.extend_from_slice(&1u16.to_be_bytes());
    reply.extend_from_slice(&ETHERTYPE_IPV4.to_be_bytes());
    reply.push(6);
    reply.push(4);
    reply.extend_from_slice(&2u16.to_be_bytes()); // ARP reply
    reply.extend_from_slice(&GATEWAY_MAC);
    reply.extend_from_slice(target_ip);
    reply.extend_from_slice(sender_mac);
    reply.extend_from_slice(sender_ip);
    Some(reply)
}

/// 仮想ゲートウェイ宛のIPv4（ICMP Echo / DHCP）を処理する。
fn handle_ipv4(src_mac: &[u8], packet: &[u8]) -> Option<Vec<u8>> {
    if packet.len() < 20 || (packet[0] >> 4) != 4 {
        return None;
    }
    let ihl = usize::from(packet[0] & 0x0f) * 4;
    let total_len = usize::from(u16::from_be_bytes([packet[2], packet[3]]));
    if ihl < 20 || total_len < ihl || total_len > packet.len() {
        return None;
    }
    let protocol = packet[9];
    let src_ip: [u8; 4] = packet[12..16].try_into().ok()?;
    let dst_ip: [u8; 4] = packet[16..20].try_into().ok()?;
    let body = &packet[ihl..total_len];

    match protocol {
        IP_PROTO_ICMP if dst_ip == GATEWAY_IP || dst_ip == DNS_IP => {
            handle_icmp_echo(src_mac, src_ip, dst_ip, body)
        }
        IP_PROTO_UDP => handle_udp_dhcp(src_mac, body),
        _ => None,
    }
}

/// ICMP Echo Request (type 8) に対して Echo Reply (type 0) を生成する。
fn handle_icmp_echo(
    guest_mac: &[u8],
    guest_ip: [u8; 4],
    local_ip: [u8; 4],
    icmp: &[u8],
) -> Option<Vec<u8>> {
    if icmp.len() < 8 || icmp[0] != 8 || icmp[1] != 0 {
        return None;
    }
    let mut reply_icmp = icmp.to_vec();
    reply_icmp[0] = 0; // Echo Reply
    reply_icmp[2] = 0;
    reply_icmp[3] = 0;
    let checksum = internet_checksum(&reply_icmp);
    reply_icmp[2..4].copy_from_slice(&checksum.to_be_bytes());
    Some(build_ipv4_frame(
        guest_mac,
        local_ip,
        guest_ip,
        IP_PROTO_ICMP,
        &reply_icmp,
    ))
}

/// DHCP DISCOVER / REQUEST に対して OFFER / ACK を返す。
fn handle_udp_dhcp(guest_mac: &[u8], udp: &[u8]) -> Option<Vec<u8>> {
    if udp.len() < 8 + 240 {
        return None;
    }
    let src_port = u16::from_be_bytes([udp[0], udp[1]]);
    let dst_port = u16::from_be_bytes([udp[2], udp[3]]);
    if src_port != 68 || dst_port != 67 {
        return None;
    }
    let bootp = &udp[8..];
    if bootp[0] != 1 || bootp[1] != 1 || bootp[2] != 6 || bootp[236..240] != DHCP_MAGIC_COOKIE {
        return None;
    }
    let msg_type = find_dhcp_message_type(&bootp[240..])?;
    let reply_type = match msg_type {
        1 => 2u8, // DISCOVER -> OFFER
        3 => 5u8, // REQUEST -> ACK
        _ => return None,
    };

    let mut reply = vec![0u8; 240];
    reply[0] = 2; // BOOTREPLY
    reply[1] = 1; // Ethernet
    reply[2] = 6; // MAC len
    reply[4..8].copy_from_slice(&bootp[4..8]); // xid
    reply[10..12].copy_from_slice(&bootp[10..12]); // flags
    reply[16..20].copy_from_slice(&GUEST_IP); // yiaddr
    reply[20..24].copy_from_slice(&GATEWAY_IP); // siaddr
    reply[28..34].copy_from_slice(&bootp[28..34]); // chaddr
    reply[236..240].copy_from_slice(&DHCP_MAGIC_COOKIE);

    // DHCP Options: message type, server id, lease time, subnet, router, DNS, end
    reply.extend_from_slice(&[53, 1, reply_type]);
    reply.extend_from_slice(&[54, 4]);
    reply.extend_from_slice(&GATEWAY_IP);
    reply.extend_from_slice(&[51, 4, 0x00, 0x01, 0x51, 0x80]); // 86400s
    reply.extend_from_slice(&[1, 4]);
    reply.extend_from_slice(&SUBNET_MASK);
    reply.extend_from_slice(&[3, 4]);
    reply.extend_from_slice(&GATEWAY_IP);
    reply.extend_from_slice(&[6, 4]);
    reply.extend_from_slice(&DNS_IP);
    reply.push(255);

    let udp_len = (8 + reply.len()) as u16;
    let mut udp_packet = Vec::with_capacity(usize::from(udp_len));
    udp_packet.extend_from_slice(&67u16.to_be_bytes());
    udp_packet.extend_from_slice(&68u16.to_be_bytes());
    udp_packet.extend_from_slice(&udp_len.to_be_bytes());
    udp_packet.extend_from_slice(&0u16.to_be_bytes()); // UDP checksum 0 (IPv4 optional)
    udp_packet.extend_from_slice(&reply);

    let broadcast = (u16::from_be_bytes([bootp[10], bootp[11]]) & 0x8000) != 0;
    let dst_mac = if broadcast {
        &[0xff; 6][..]
    } else {
        guest_mac
    };
    let dst_ip = if broadcast {
        [255, 255, 255, 255]
    } else {
        GUEST_IP
    };
    Some(build_ipv4_frame(
        dst_mac,
        GATEWAY_IP,
        dst_ip,
        IP_PROTO_UDP,
        &udp_packet,
    ))
}

/// DHCPオプション領域から option 53 (Message Type) の値を取り出す。
fn find_dhcp_message_type(options: &[u8]) -> Option<u8> {
    let mut i = 0;
    while i < options.len() {
        match options[i] {
            0 => i += 1,
            255 => break,
            code => {
                let len = usize::from(*options.get(i + 1)?);
                let data_start = i + 2;
                let data_end = data_start.checked_add(len)?;
                if data_end > options.len() {
                    return None;
                }
                if code == 53 && len == 1 {
                    return Some(options[data_start]);
                }
                i = data_end;
            }
        }
    }
    None
}

/// Ethernet + IPv4ヘッダを組み立て、ペイロードを包んだ完全フレームを返す。
fn build_ipv4_frame(
    dst_mac: &[u8],
    src_ip: [u8; 4],
    dst_ip: [u8; 4],
    protocol: u8,
    payload: &[u8],
) -> Vec<u8> {
    let total_len = (20 + payload.len()) as u16;
    let mut ip_header = [0u8; 20];
    ip_header[0] = 0x45;
    ip_header[2..4].copy_from_slice(&total_len.to_be_bytes());
    ip_header[6] = 0x40; // Don't Fragment
    ip_header[8] = 64; // TTL
    ip_header[9] = protocol;
    ip_header[12..16].copy_from_slice(&src_ip);
    ip_header[16..20].copy_from_slice(&dst_ip);
    let hdr_sum = internet_checksum(&ip_header);
    ip_header[10..12].copy_from_slice(&hdr_sum.to_be_bytes());

    let mut frame = Vec::with_capacity(14 + 20 + payload.len());
    frame.extend_from_slice(dst_mac);
    frame.extend_from_slice(&GATEWAY_MAC);
    frame.extend_from_slice(&ETHERTYPE_IPV4.to_be_bytes());
    frame.extend_from_slice(&ip_header);
    frame.extend_from_slice(payload);
    frame
}

/// RFC 1071の1の補数和チェックサムを計算する。
fn internet_checksum(data: &[u8]) -> u16 {
    let mut sum = 0u32;
    let mut chunks = data.chunks_exact(2);
    for pair in &mut chunks {
        sum += u32::from(u16::from_be_bytes([pair[0], pair[1]]));
    }
    if let Some(&last) = chunks.remainder().first() {
        sum += u32::from(last) << 8;
    }
    while (sum >> 16) != 0 {
        sum = (sum & 0xffff) + (sum >> 16);
    }
    !(sum as u16)
}
