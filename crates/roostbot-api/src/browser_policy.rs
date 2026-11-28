//! 浏览器出口策略：一个地址"该不该被浏览器连"的**判定表**。
//!
//! 迁移自 dsalpha `src/ptc_agent/core/sandbox/browser_runtime/proxy.py` 的
//! `refused()` 与 `protocol.py` 的 `METADATA_HOSTS` / `SERVICE_PORTS` / `DOCKER_HOSTS`。
//! 设计见 `docs/design/browser.md` §4.3。
//!
//! # 这是判定，不是强制
//!
//! 本模块只回答"允许 / 拒绝 + 稳定理由"，**不**安装任何拦截。真正的强制要在沙箱里
//! 跑出口代理、让 Chrome 以 `--proxy-server` 指过去，并且**按解析后的地址**判
//! （一个名字可能解析出多个地址，任一被拒就整名拒绝）——那是下一批。
//!
//! 所以这里有一条刻意保留的宽松：只有**字面量地址**和**回环保留名**会被判死；
//! 任意域名（`example.com`、`internal.corp`）一律放行，因为不解析就无法知道它
//! 指向哪里。宁可现在放行也不写一个"看起来拦住了"的假象。
//!
//! # 规则（顺序即优先级）
//!
//! | 顺序 | 类别 | 结论 |
//! |---|---|---|
//! | 1 | 云 metadata（地址或名字） | `Deny("cloud_metadata")` |
//! | 2 | docker 宿主别名 | `Deny("docker_host")` |
//! | 3 | link-local（`169.254/16`、`fe80::/10`） | `Deny("link_local")` |
//! | 4 | 回环（`localhost`、`*.localhost`、`127/8`、`::1`、`0.0.0.0`、`::`） | 机器自用端口 → `Deny("service_port")`；不在 [`LOOPBACK_ALLOWED_PORTS`] → `Deny("loopback_port_not_allowed")`；否则 `Allow` |
//! | 5 | 私网（`10/8`、`172.16/12`、`192.168/16`、`fc00::/7`） | `Deny("private_network")` |
//! | 6 | 其余 | `Allow` |
//!
//! **回环默认拒绝**是有意的：用户自己的应用跑在一批常见端口上（见白名单），
//! 其余端口不该是页面能碰的——尤其不能碰这台机器的自用端口。机器自用端口即使被
//! 写进白名单也先拒（`service_port` 在 `loopback_port_not_allowed` 之前）。
//!
//! 判定只看**地址**，不看 URL 文本：`::ffff:127.0.0.1`、`[::1]`、
//! `metadata.google.internal.`（尾点）、大小写都归一到同一套规则。

use std::net::{IpAddr, Ipv4Addr, Ipv6Addr};
use std::sync::LazyLock;

/// 出口判定结果。`Deny` 的 `&'static str` 是**稳定理由**（日志 / 测试断言用），
/// 不是给用户看的句子。
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum EgressVerdict {
    /// 允许浏览器连这个地址。
    Allow,
    /// 拒绝。理由取值见 [`DENY_REASONS`]。
    Deny(&'static str),
}

impl EgressVerdict {
    /// 是否放行（调用方读起来比 `matches!` 直白）。
    #[must_use]
    pub const fn is_allowed(self) -> bool {
        matches!(self, Self::Allow)
    }

    /// 拒绝理由；放行时为 `None`。
    #[must_use]
    pub const fn reason(self) -> Option<&'static str> {
        match self {
            Self::Allow => None,
            Self::Deny(reason) => Some(reason),
        }
    }
}

impl std::fmt::Display for EgressVerdict {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::Allow => f.write_str("allow"),
            Self::Deny(reason) => write!(f, "deny({reason})"),
        }
    }
}

/// 全部拒绝理由（稳定字符串，测试与日志据此断言）。
pub const DENY_REASONS: &[&str] = &[
    "empty_host",
    "cloud_metadata",
    "docker_host",
    "link_local",
    "service_port",
    "loopback_port_not_allowed",
    "private_network",
];

/// 云 metadata 的**地址**（AWS / ECS / EKS IPv6 / 阿里云）。
///
/// 这些地址后面是云主机的凭据，任何端口、任何协议都不该被页面读到。
pub const METADATA_ADDRESSES: &[&str] = &[
    "169.254.169.254",
    "169.254.170.2",
    "fd00:ec2::254",
    "100.100.100.200",
];

/// 云 metadata 的**主机名**（大小写与尾点由 [`normalize_host`] 归一）。
pub const METADATA_HOSTS: &[&str] = &[
    "metadata.google.internal",
    "metadata.goog",
    "metadata.azure.com",
    "metadata.azure.internal",
];

/// 容器到达宿主机的别名：一条能绕过"这是容器内回环"的后门。
pub const DOCKER_HOSTS: &[&str] = &[
    "host.docker.internal",
    "gateway.docker.internal",
    "host.containers.internal",
];

/// 这台机器**自用**的端口：浏览器的引擎流 / 桥 / 出口代理、Daytona toolbox、
/// computer use、terminal、E2B agent、Docker daemon。
///
/// 与 dsalpha `protocol.py::SERVICE_PORTS` 同表。它们在任何"这台机器"的地址上
/// 都拒绝，**即使**被误写进回环白名单。
pub const SERVICE_PORTS: &[u16] = &[9223, 9224, 9225, 2280, 22220, 22222, 49983, 2375, 2376];

/// 回环上**明确允许**的应用端口：用户自己的应用常在这里跑。
///
/// 默认拒绝、按需放行：回环上还有这台机器的自用端口（[`SERVICE_PORTS`]）和一堆
/// 不该被页面碰到的东西。部署若要加口子，用 [`check_browser_egress_with`] 传自己的
/// 白名单，而不是改这个常量（改常量会影响所有部署）。
pub const LOOPBACK_ALLOWED_PORTS: &[u16] = &[
    80, 443, 3000, 3001, 4173, 5000, 5173, 8000, 8001, 8080, 8888,
];

/// 浏览器能不能连 `host:port`。
///
/// `host` 是**主机名或字面量地址**，不含端口、不含 scheme（调用方先拆开）；
/// IPv6 可以带方括号，允许带 zone id（`%eth0`），允许尾点。
#[must_use]
pub fn check_browser_egress(host: &str, port: u16) -> EgressVerdict {
    check_browser_egress_with(host, port, LOOPBACK_ALLOWED_PORTS)
}

/// 同 [`check_browser_egress`]，但回环白名单由调用方给（部署可配）。
///
/// `loopback_ports` 只影响**回环**一类；机器自用端口仍然先拒。
#[must_use]
pub fn check_browser_egress_with(host: &str, port: u16, loopback_ports: &[u16]) -> EgressVerdict {
    let host = normalize_host(host);
    if host.is_empty() {
        return EgressVerdict::Deny("empty_host");
    }
    if METADATA_HOSTS.contains(&host.as_str()) {
        return EgressVerdict::Deny("cloud_metadata");
    }
    if DOCKER_HOSTS.contains(&host.as_str()) {
        return EgressVerdict::Deny("docker_host");
    }
    match host.parse::<IpAddr>() {
        Ok(IpAddr::V4(address)) => check_v4(address, port, loopback_ports),
        Ok(IpAddr::V6(address)) => check_v6(address, port, loopback_ports),
        // 不是字面量地址：回环保留名能判，其余名字不解析就判不了（见模块文档）。
        Err(_) if is_loopback_name(&host) => check_loopback(port, loopback_ports),
        Err(_) => EgressVerdict::Allow,
    }
}

/// 这个端口是不是这台机器自用的（[`SERVICE_PORTS`]）。
#[must_use]
pub fn is_service_port(port: u16) -> bool {
    SERVICE_PORTS.contains(&port)
}

/// 这个 host 是不是**这台机器**：回环的保留名，或解析成回环 / 未指定地址的字面量
/// （`127/8`、`0.0.0.0`、`::1`、`::`，含 IPv4-mapped 写法）。
///
/// 与 [`check_browser_egress`] 共用同一套归一化：方括号、zone id、尾点、大小写都
/// 不影响结论。名字（`example.com`）一律 **false**：不解析就不知道它指向哪。
#[must_use]
pub fn is_loopback_host(host: &str) -> bool {
    let host = normalize_host(host);
    if host.is_empty() {
        return false;
    }
    if is_loopback_name(&host) {
        return true;
    }
    match host.parse::<IpAddr>() {
        Ok(IpAddr::V4(address)) => address.is_loopback() || address.is_unspecified(),
        Ok(IpAddr::V6(address)) => match as_ipv4(address) {
            Some(mapped) => mapped.is_loopback() || mapped.is_unspecified(),
            None => address.is_loopback() || address.is_unspecified(),
        },
        Err(_) => false,
    }
}

/// 归一化：去空白、去方括号、去 IPv6 zone id、去尾点、转小写。
fn normalize_host(host: &str) -> String {
    let trimmed = host.trim();
    let unbracketed = trimmed
        .strip_prefix('[')
        .and_then(|rest| rest.strip_suffix(']'))
        .unwrap_or(trimmed);
    let unzoned = unbracketed.split('%').next().unwrap_or(unbracketed);
    unzoned.trim_end_matches('.').to_ascii_lowercase()
}

/// 回环的保留名：`localhost` 与 RFC 6761 的 `*.localhost`。
fn is_loopback_name(host: &str) -> bool {
    host == "localhost"
        || host == "localhost.localdomain"
        || host == "ip6-localhost"
        || host == "ip6-loopback"
        || host.ends_with(".localhost")
}

fn check_v4(address: Ipv4Addr, port: u16, loopback_ports: &[u16]) -> EgressVerdict {
    if is_metadata_v4(address) {
        return EgressVerdict::Deny("cloud_metadata");
    }
    if address.is_link_local() {
        return EgressVerdict::Deny("link_local");
    }
    if address.is_loopback() || address.is_unspecified() {
        return check_loopback(port, loopback_ports);
    }
    if address.is_private() {
        return EgressVerdict::Deny("private_network");
    }
    EgressVerdict::Allow
}

fn check_v6(address: Ipv6Addr, port: u16, loopback_ports: &[u16]) -> EgressVerdict {
    // `::ffff:a.b.c.d` 与已废弃的 `::a.b.c.d` 连到的是同一个 IPv4：先按 IPv4 判，
    // 否则 `::ffff:169.254.169.254` 会绕过 metadata 规则。
    if let Some(mapped) = as_ipv4(address) {
        return check_v4(mapped, port, loopback_ports);
    }
    if METADATA_V6.iter().any(|known| *known == address) {
        return EgressVerdict::Deny("cloud_metadata");
    }
    if is_link_local_v6(address) {
        return EgressVerdict::Deny("link_local");
    }
    if address.is_loopback() || address.is_unspecified() {
        return check_loopback(port, loopback_ports);
    }
    if is_unique_local_v6(address) {
        return EgressVerdict::Deny("private_network");
    }
    EgressVerdict::Allow
}

/// "这台机器"的地址：先看自用端口，再看白名单，最后默认拒绝。
fn check_loopback(port: u16, loopback_ports: &[u16]) -> EgressVerdict {
    if is_service_port(port) {
        return EgressVerdict::Deny("service_port");
    }
    if loopback_ports.contains(&port) {
        return EgressVerdict::Allow;
    }
    EgressVerdict::Deny("loopback_port_not_allowed")
}

/// `169.254.169.254` / `169.254.170.2` / `100.100.100.200`：metadata 先于 link-local
/// 判，理由才准确（后者会把这些都归到 link-local）。
fn is_metadata_v4(address: Ipv4Addr) -> bool {
    let octets = address.octets();
    METADATA_V4.contains(&octets)
}

/// `fe80::/10`：前 10 位是 `1111111010`。
fn is_link_local_v6(address: Ipv6Addr) -> bool {
    address.segments()[0] & 0xffc0 == 0xfe80
}

/// `fc00::/7`（唯一本地地址）：前 7 位是 `1111110`。
fn is_unique_local_v6(address: Ipv6Addr) -> bool {
    address.segments()[0] & 0xfe00 == 0xfc00
}

/// IPv4-mapped 或 IPv4-compatible 的 IPv6 地址，还原成 IPv4。
fn as_ipv4(address: Ipv6Addr) -> Option<Ipv4Addr> {
    if let Some(mapped) = address.to_ipv4_mapped() {
        return Some(mapped);
    }
    let segments = address.segments();
    // `::` 与 `::1` 是 unspecified / loopback 本身，不是 IPv4-compatible。
    if segments[..6] == [0; 6] && (segments[6] != 0 || segments[7] > 1) {
        let octets = address.octets();
        return Some(Ipv4Addr::new(
            octets[12], octets[13], octets[14], octets[15],
        ));
    }
    None
}

/// [`METADATA_ADDRESSES`] 里 IPv6 那部分，解析一次复用。
static METADATA_V6: LazyLock<Vec<Ipv6Addr>> = LazyLock::new(|| {
    METADATA_ADDRESSES
        .iter()
        .filter_map(|text| text.parse::<Ipv6Addr>().ok())
        .collect()
});

/// [`METADATA_ADDRESSES`] 里 IPv4 那部分，解析一次复用。
static METADATA_V4: LazyLock<Vec<[u8; 4]>> = LazyLock::new(|| {
    METADATA_ADDRESSES
        .iter()
        .filter_map(|text| text.parse::<Ipv4Addr>().ok())
        .map(|address| address.octets())
        .collect()
});

#[cfg(test)]
mod tests {
    use super::*;

    /// 断言放行（失败时把理由打出来，省得再手动跑一遍）。
    fn allowed(host: &str, port: u16) {
        assert_eq!(
            check_browser_egress(host, port),
            EgressVerdict::Allow,
            "{host}:{port} 应放行"
        );
    }

    /// 断言拒绝，且理由是 `reason`。
    fn denied(host: &str, port: u16, reason: &'static str) {
        assert_eq!(
            check_browser_egress(host, port),
            EgressVerdict::Deny(reason),
            "{host}:{port} 应拒绝"
        );
    }

    /// 云 metadata：地址、名字、大小写、尾点、IPv6、映射地址，一并拒。
    #[test]
    fn cloud_metadata_is_refused_by_every_spelling() {
        for (host, port) in [
            ("169.254.169.254", 80),
            ("169.254.169.254", 443),
            ("169.254.170.2", 80),   // ECS task metadata
            ("100.100.100.200", 80), // 阿里云（不是 link-local）
            ("fd00:ec2::254", 443),  // AWS IPv6 IMDS
            ("[fd00:ec2::254]", 443),
            ("metadata.google.internal", 80),
            ("METADATA.GOOGLE.INTERNAL", 443),
            ("metadata.google.internal.", 443),
            ("metadata.goog", 80),
            ("metadata.azure.com", 443),
            ("::ffff:169.254.169.254", 80),
        ] {
            denied(host, port, "cloud_metadata");
        }
        // 名字后面带端口不是 `host` 参数的事：调用方先拆端口，这里只接 host。
        allowed("notmetadata.example.com", 80);
    }

    /// link-local 段的其它地址：拒，但理由不同于 metadata。
    #[test]
    fn link_local_is_refused_but_metadata_is_named_first() {
        for (host, port) in [
            ("169.254.1.1", 80),
            ("169.254.255.255", 8080),
            ("fe80::1", 443),
        ] {
            denied(host, port, "link_local");
        }
        // 边界：169.254.0.0 与 fe80::（/10 的开头）也在同一条规则里。
        denied("169.254.0.1", 80, "link_local");
        denied("[fe80::abcd%eth0]", 80, "link_local");
        // 169.253.x 不是 link-local。
        allowed("169.253.1.1", 443);
    }

    /// 回环默认拒绝：只有白名单端口放行。
    #[test]
    fn loopback_is_denied_unless_the_port_is_allowlisted() {
        for host in [
            "localhost",
            "127.0.0.1",
            "127.9.9.9",
            "::1",
            "[::1]",
            "0.0.0.0",
            "::",
        ] {
            denied(host, 5001, "loopback_port_not_allowed");
        }
        for port in [
            80, 443, 3000, 3001, 4173, 5000, 5173, 8000, 8001, 8080, 8888,
        ] {
            allowed("127.0.0.1", port);
            allowed("localhost", port);
            allowed("[::1]", port);
        }
        // 大小写、尾点、RFC 6761 的子域都算"这台机器"。
        allowed("LOCALHOST", 3000);
        denied("LOCALHOST.", 9999, "loopback_port_not_allowed");
        denied("app.localhost", 9999, "loopback_port_not_allowed");
        allowed("app.localhost", 3000);
        allowed("localhost.localdomain", 8080);
    }

    /// 机器自用端口先于白名单：就算被误写进白名单也拒。
    #[test]
    fn the_machines_own_service_ports_win_over_an_allowlist() {
        for port in [9223, 9224, 9225, 2280, 22220, 22222, 49983, 2375, 2376] {
            denied("127.0.0.1", port, "service_port");
            denied("localhost", port, "service_port");
        }
        // 白名单里也写着 9225，仍然 service_port 优先。
        assert_eq!(
            check_browser_egress_with("127.0.0.1", 9225, &[9225]),
            EgressVerdict::Deny("service_port")
        );
        assert!(is_service_port(9225));
        assert!(!is_service_port(8931), "浏览器 MCP 端口不是机器自用端口");
    }

    /// 私网段默认拒绝，边界值不能连坐。
    #[test]
    fn private_networks_are_denied_at_their_edges() {
        for host in [
            "10.0.0.1",
            "10.255.255.255",
            "172.16.0.1",
            "172.31.255.255",
            "192.168.0.1",
        ] {
            denied(host, 443, "private_network");
        }
        for host in [
            "9.255.255.255",
            "11.0.0.1",
            "172.15.255.255",
            "172.32.0.1",
            "192.167.1.1",
            "192.169.0.1",
        ] {
            allowed(host, 443);
        }
        // IPv6 的私网段（ULA）与公网地址。
        denied("fd00::1", 443, "private_network");
        denied("fc00::1", 443, "private_network");
        allowed("2001:4860:4860::8888", 443);
    }

    /// docker 宿主别名是回环的后门，单独一类。
    #[test]
    fn docker_host_aliases_are_refused() {
        for host in [
            "host.docker.internal",
            "gateway.docker.internal",
            "host.containers.internal",
        ] {
            denied(host, 8080, "docker_host");
            denied(host, 80, "docker_host");
        }
        denied("HOST.DOCKER.INTERNAL", 80, "docker_host");
    }

    /// 公网地址与普通域名放行（本批不解析域名，见模块文档）。
    #[test]
    fn public_addresses_and_names_are_allowed() {
        for (host, port) in [
            ("93.184.216.34", 443),
            ("8.8.8.8", 53),
            ("example.com", 443),
            ("news.ycombinator.com", 80),
            ("sub.internal.corp", 8443),
        ] {
            allowed(host, port);
        }
        assert!(check_browser_egress("example.com", 443).is_allowed());
        assert_eq!(check_browser_egress("example.com", 443).reason(), None);
    }

    /// IPv4-mapped / IPv4-compatible 的 IPv6 不能绕过任何一条规则。
    #[test]
    fn mapped_ipv4_cannot_smuggle_through_ipv6() {
        denied("::ffff:127.0.0.1", 9225, "service_port");
        denied("::ffff:127.0.0.1", 5001, "loopback_port_not_allowed");
        allowed("::ffff:127.0.0.1", 5173);
        denied("::ffff:169.254.170.2", 80, "cloud_metadata");
        denied("::ffff:10.1.2.3", 443, "private_network");
        allowed("::ffff:93.184.216.34", 443);
        // 已废弃的 IPv4-compatible 写法同样按 IPv4 判。
        denied("::10.1.2.3", 443, "private_network");
        allowed("::93.184.216.34", 443);
    }

    /// 回环白名单可配（部署加自己的应用端口）。
    #[test]
    fn the_loopback_allowlist_is_configurable() {
        denied("127.0.0.1", 7777, "loopback_port_not_allowed");
        assert_eq!(
            check_browser_egress_with("127.0.0.1", 7777, &[7777]),
            EgressVerdict::Allow
        );
        // 配了白名单也不影响其它类别。
        assert_eq!(
            check_browser_egress_with("169.254.169.254", 7777, &[7777]),
            EgressVerdict::Deny("cloud_metadata")
        );
        assert_eq!(
            check_browser_egress_with("10.0.0.1", 7777, &[7777]),
            EgressVerdict::Deny("private_network")
        );
    }

    /// 空 host 是配置错误，不是放行。
    #[test]
    fn an_empty_host_is_refused() {
        for host in ["", "   ", "[]"] {
            denied(host, 80, "empty_host");
        }
    }

    /// 理由都在 [`DENY_REASONS`] 里，方便日志 / 前端枚举。
    #[test]
    fn every_denial_reason_is_declared() {
        let sampled = [
            ("", 80_u16),
            ("169.254.169.254", 80),
            ("host.docker.internal", 80),
            ("169.254.1.1", 80),
            ("127.0.0.1", 9225),
            ("127.0.0.1", 9999),
            ("10.0.0.1", 80),
        ];
        for (host, port) in sampled {
            let reason = check_browser_egress(host, port)
                .reason()
                .unwrap_or_else(|| panic!("{host}:{port} 应被拒"));
            assert!(DENY_REASONS.contains(&reason), "理由 {reason} 未登记");
        }
        assert!(EgressVerdict::Allow.is_allowed(), "Allow 就是放行");
        assert_eq!(EgressVerdict::Deny("x").to_string(), "deny(x)");
    }

    /// "这台机器"的判定与出口规则同一口径：回环名/地址是，metadata/私网/公网不是。
    #[test]
    fn the_loopback_classification_matches_the_egress_rule() {
        for host in [
            "localhost",
            "LOCALHOST.",
            "app.localhost",
            "127.0.0.1",
            "127.9.9.9",
            "[::1]",
            "::1",
            "0.0.0.0",
            "::",
            "::ffff:127.0.0.1",
        ] {
            assert!(is_loopback_host(host), "{host} 应是这台机器");
        }
        for host in [
            "169.254.169.254",
            "10.0.0.1",
            "192.168.1.1",
            "example.com",
            "host.docker.internal",
            "",
            "[]",
            "fd00::1",
        ] {
            assert!(!is_loopback_host(host), "{host} 不该是这台机器");
        }
    }
}
