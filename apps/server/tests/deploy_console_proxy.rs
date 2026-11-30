//! 部署契约（issue #235）：前端下单/轮询走的 `/console-api/` 必须由 nginx
//! 同源反代到 Console，并且把用户 Bearer 与请求体类型原样透传。
//!
//! 这里不启动 nginx（CI 没有 Console 上游）；它守住配置本身：路径、上游、
//! 透传头一旦被改掉，这个测试先失败，而不是等线上点“订阅”收到 404。

const NGINX: &str = include_str!("../../../deploy/nginx.conf");

fn console_location_block() -> &'static str {
    NGINX
        .split("location /console-api/")
        .nth(1)
        .and_then(|rest| rest.split('}').next())
        .expect("deploy/nginx.conf 必须有 location /console-api/ 块")
}

#[test]
fn console_api_is_proxied_same_origin_to_console() {
    let block = console_location_block();
    assert!(
        block.contains("proxy_pass https://www.roostbots.com/console-api/;"),
        "Console 订单/支付必须同源反代，不能落到本服务：{block}"
    );
    assert!(
        block.contains("proxy_set_header Authorization $http_authorization;"),
        "用户 Bearer 必须透传给 Console：{block}"
    );
    assert!(
        block.contains("proxy_set_header Content-Type $http_content_type;"),
        "下单的 JSON Content-Type 必须透传：{block}"
    );
    assert!(
        block.contains("proxy_ssl_server_name on;"),
        "HTTPS 上游需要 SNI：{block}"
    );
}

#[test]
fn console_proxy_verifies_the_upstream_certificate() {
    // 这个 location 会转发用户的 Bearer：只开 SNI 不校验证书时，中间人可以
    // 冒充 Console 拿到凭据并篡改订单响应。
    let block = console_location_block();
    assert!(
        block.contains("proxy_ssl_verify on;"),
        "必须验证 Console 上游证书：{block}"
    );
    assert!(
        block.contains("proxy_ssl_trusted_certificate /etc/ssl/certs/ca-certificates.crt;"),
        "验证需要信任锚；nginx:1.27-alpine 自带 ca-certificates：{block}"
    );
}

#[test]
fn roostbot_has_no_order_or_callback_route() {
    // 订单与支付回调归 Console；本服务只提供 /api/v1/billing/roost 查询，
    // nginx 不得把 /console-api/ 误配到 server。
    let block = console_location_block();
    assert!(
        !block.contains("http://server:8000"),
        "订单代理不能指向 roostbot server（无订单表/回调端点）：{block}"
    );
    assert!(
        !NGINX.contains("location /console-api/v1/billing/orders"),
        "不应为订单路径单独建本服务路由"
    );
}
