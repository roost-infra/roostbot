//! 完整回合的**性能探针**（不是测试，用 `--ignored` 跑）。
//!
//! 目的：回答"每轮装配到底占多少"。用进程内的 echo 模型（`local` provider，不联网、
//! 不睡眠），所以测到的就是 **harness 自己的开销**：装配 + 引擎循环 + 落库（内存）。
//!
//! 用法：
//! ```text
//! cargo test -p roostbot-api --lib turn_bench -- --ignored --nocapture
//! ```
//! 跑起来之后可以另外用 `sample <pid>` 抓调用树（macOS 自带）。

#![cfg(test)]

use std::sync::Arc;
use std::time::{Duration, Instant};

use roostbot_core::ThreadId;
use roostbot_models::catalog::{FixedModelFactory, ModelCatalog};
use roostbot_protocol::TurnStatus;

use crate::catalog::ModelFactory;
use crate::state::AppState;
use crate::turn::{StartTurn, start_turn};

const CATALOG: &str = r#"{
  "default": "echo",
  "providers": { "local": {"base_url": "", "api_key_env": "UNUSED"} },
  "models": [
    {"key":"echo","display_name":"Echo","provider":"local","model_id":"echo",
     "tier":0,"visible":true,"context_window":128000,"reasoning_efforts":[]}
  ]
}"#;

fn settings(tag: &str) -> roostbot_core::Settings {
    roostbot_core::Settings {
        env: roostbot_core::Env::Dev,
        addr: "127.0.0.1:0".to_owned(),
        log_filter: "warn".to_owned(),
        database_url: None,
        db_max_connections: 1,
        market_base_url: None,
        market_disabled: true,
        integrations: roostbot_core::IntegrationSettings::default(),
        data_dir: std::env::temp_dir().join(format!("roostbot-bench-{tag}")),
        jwks_url: None,
        jwt_audience: "authenticated".to_owned(),
        service_token: None,
    }
}

fn state() -> AppState {
    let catalog = Arc::new(ModelCatalog::from_json(CATALOG).expect("目录合法"));
    let echo = roostbot_models::demo_model::EchoModel;
    AppState::builder(settings("turn"), None)
        .with_catalog(catalog)
        .with_model_factory(Arc::new(FixedModelFactory::new(
            Arc::new(echo) as Arc<dyn roostbot_agent::model::Model>
        )))
        .build()
}

async fn one_turn(state: &AppState, index: u32) -> Duration {
    let thread = ThreadId::now();
    let started = Instant::now();
    start_turn(
        state,
        StartTurn::user(thread, "bench-user".to_owned(), format!("第 {index} 轮")),
    )
    .await
    .expect("回合被接受");
    for _ in 0..500_000 {
        if let Ok(stored) = state.stores.thread.load(thread).await
            && stored
                .turns
                .last()
                .is_some_and(|turn| turn.status != TurnStatus::Running)
        {
            return started.elapsed();
        }
        // 忙让出而不是 sleep：探针要测的是回合本身的开销，不是调度粒度。
        tokio::task::yield_now().await;
    }
    panic!("回合没结束");
}

/// 跑固定时长，打印每轮耗时分布。默认 20 秒——足够 `sample` 抓调用树。
#[tokio::test(flavor = "multi_thread")]
#[ignore = "性能探针：cargo test --lib turn_bench -- --ignored --nocapture"]
async fn turn_cost() {
    let state = state();
    // 预热：第一轮含一次性的初始化（目录、技能扫描、中间件链）。
    let warm = one_turn(&state, 0).await;
    println!("首轮（含一次性初始化）: {warm:?}");

    let budget = std::env::var("BENCH_SECS")
        .ok()
        .and_then(|v| v.parse::<u64>().ok())
        .map_or(20, |v| v);
    let deadline = Instant::now() + Duration::from_secs(budget);
    let mut samples: Vec<Duration> = Vec::new();
    let mut index = 1;
    while Instant::now() < deadline || samples.len() < 20 {
        samples.push(one_turn(&state, index).await);
        index += 1;
    }

    samples.sort();
    let total: Duration = samples.iter().sum();
    let mean = total / u32::try_from(samples.len()).unwrap_or(1);
    let p50 = samples[samples.len() / 2];
    let p95 = samples[samples.len() * 95 / 100];
    println!(
        "轮数 {} / 总耗时 {:?} / 平均 {:?} / p50 {:?} / p95 {:?} / 最快 {:?} / 最慢 {:?}",
        samples.len(),
        total,
        mean,
        p50,
        p95,
        samples.first().unwrap(),
        samples.last().unwrap()
    );
    let per_sec = f64::from(u32::try_from(samples.len()).unwrap_or(u32::MAX)) / total.as_secs_f64();
    println!("吞吐: {per_sec:.1} 回合/秒（进程内 echo 模型，无网络、无 DB）");
    let _: Arc<dyn ModelFactory> = Arc::new(FixedModelFactory::new(Arc::new(
        roostbot_models::demo_model::EchoModel,
    )));
}
