//! 真实网络调用（默认不跑）。
//!
//! ```bash
//! OPENAI_API_KEY=sk-... \
//! ROOSTBOT_OPENAI_BASE_URL=https://api.deepseek.com/v1 \
//! ROOSTBOT_OPENAI_MODEL=deepseek-chat \
//! cargo test -p roostbot-providers --test live_openai -- --ignored
//! ```
//!
//! 不接进 `roostbot-api`：密钥与配置管理是下一件事，这里只验证适配器本身能真调用。

use roostbot_agent::message::Message;
use roostbot_agent::model::{ModelRequest, StreamPiece};
use roostbot_providers::{OpenAiCompatConfig, build_model};

#[tokio::test]
#[ignore = "需要 OPENAI_API_KEY + ROOSTBOT_OPENAI_BASE_URL，默认不跑"]
async fn live_openai_compatible_model_answers() {
    let base_url = std::env::var("ROOSTBOT_OPENAI_BASE_URL")
        .expect("设置 ROOSTBOT_OPENAI_BASE_URL（例：https://api.deepseek.com/v1）");
    let api_key = std::env::var("OPENAI_API_KEY").expect("设置 OPENAI_API_KEY");
    let model_name =
        std::env::var("ROOSTBOT_OPENAI_MODEL").unwrap_or_else(|_| "gpt-4o-mini".to_owned());

    let model =
        build_model(&OpenAiCompatConfig::new(base_url, api_key, model_name)).expect("配置应合法");

    let request = ModelRequest {
        system: Some("用一句话回答。".to_owned()),
        messages: vec![Message::user("1+1 等于几？")],
        tools: Vec::new(),
        temperature: Some(0.0),
        max_output_tokens: Some(64),
    };

    let mut pieces = Vec::new();
    let response = model
        .stream(&request, &mut |piece: StreamPiece| pieces.push(piece))
        .await
        .expect("真实请求应成功");

    let text = response.text.clone().unwrap_or_default();
    assert!(!text.is_empty(), "模型应返回正文");
    assert!(
        !pieces.is_empty(),
        "stream 应真的逐片回调，而不是一次吐完整响应"
    );
    println!("live text: {text}\nusage: {:?}", response.usage);
}
