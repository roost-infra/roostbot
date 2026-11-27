//! 沙箱内的一次 reconcile：**两次往返里的第二趟**。
//!
//! 宿主负责生成与上传（第一趟），这里负责在**沙箱里、一把 flock 之内**完成四件事：
//!
//! 1. 合并 claim 账本（本工作区加入/退出这台机器的并集）；
//! 2. 清理全并集里没人 claim 的 wrapper 与文档；
//! 3. 清扫本工作区不该再看到的条目（禁用的 server 没有链接、没有文档）；
//! 4. 重建符号链接，并在**锁内**把 `config_version` 戳进本工作区配置。
//!
//! 为什么账本必须在这里合并：`_internal/tools/` 是多个工作区共享的读-改-写文件。
//! 宿主侧先读再写，两个工作区并发安装时后落地的那个会覆盖先落地的声明——输的那个
//! 工作区的 claim 消失，它刚停用的 server 留下一条永远没人能撤销的 claim。锁内的
//! 合并是唯一能让"声明"与"清扫"原子地发生在同一份账本上的位置。
//!
//! 为什么版本在锁内写：`config_version` 是合并的**结果**（entries 变了才 +1）。
//! 锁外先猜一个值，再拿着它去合并，猜错时工作区配置就与账本永久不一致。

use base64::Engine as _;
use serde::{Deserialize, Serialize};

/// 沙箱里的 Python（与 PTC 的 `PYTHON` 一致；`python` 多数镜像里不存在）。
pub const PYTHON: &str = "python3";
/// 覆盖解释器的环境变量（与 T2 的 Python 测试同一套约定）。
pub const PYTHON_ENV: &str = "ROOSTBOT_PYTHON";
/// reconcile 的超时（毫秒）：锁等 30s + 文件操作，60s 足够且不会挂死回合。
pub const RECONCILE_TIMEOUT_MS: u64 = 60_000;

/// reconcile 的输出（脚本 stdout 最后一行）。
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct ReconcileReport {
    #[serde(default)]
    pub union_version: u64,
    #[serde(default)]
    pub config_version: u64,
    #[serde(default)]
    pub union_servers: Vec<String>,
    #[serde(default)]
    pub orphaned: Vec<String>,
    #[serde(default)]
    pub pruned: Vec<String>,
    #[serde(default)]
    pub swept: Vec<String>,
    #[serde(default)]
    pub linked: u64,
}

impl ReconcileReport {
    /// 是不是一次"什么都没变"的对账（幂等验证用）。
    #[must_use]
    pub fn is_noop(&self) -> bool {
        self.orphaned.is_empty()
            && self.pruned.is_empty()
            && self.swept.is_empty()
            && self.linked == 0
    }
}

/// 脚本本体。`__ARGS_PATH__` 在构造 argv 时替换成一个 Python 字符串字面量。
///
/// 用 base64 包进 `python3 -c`：整个脚本不经过 shell，参数文件路径也不拼进命令行，
/// 因此路径里出现空格/引号/`$` 都不会改变语义。
const SCRIPT: &str = r#"
import errno, fcntl, json, os, shutil, sys, time

with open(__ARGS_PATH__, encoding="utf-8") as _fh:
    ARGS = json.load(_fh)
os.unlink(__ARGS_PATH__)

LEDGER = ARGS["ledger"]
LOCK = ARGS["lock"]
CLAIM = ARGS["claim"]
DIR_NAME = ARGS["dir_name"]
SERVERS = ARGS["servers"]
UNION_TOOLS = ARGS["union_tools"]
UNION_DOCS = ARGS["union_docs"]
WS_TOOLS = ARGS["ws_tools"]
WS_KEEP = set(ARGS["ws_keep"])
WS_CONFIG_PATH = ARGS["ws_config_path"]
WS_CONFIG = ARGS["ws_config"]
EXPECTED_DOCS = ARGS["expected_docs"]
LINKS = ARGS["links"]
GENERATION = ARGS.get("generation")


def fail(msg):
    print(json.dumps({"status": "error", "error": msg}))
    sys.exit(1)


def acquire_flock():
    parent = os.path.dirname(LOCK)
    if parent:
        os.makedirs(parent, exist_ok=True)
    fh = open(LOCK, "w")
    deadline = time.time() + 30
    while True:
        try:
            fcntl.flock(fh, fcntl.LOCK_EX | fcntl.LOCK_NB)
            return fh
        except OSError:
            if time.time() > deadline:
                fail("union flock timeout")
            time.sleep(0.2)


def read_ledger():
    try:
        with open(LEDGER, encoding="utf-8") as fh:
            data = json.load(fh)
    except (OSError, ValueError):
        return {}
    return data if isinstance(data, dict) else {}


def write_json(path, data):
    parent = os.path.dirname(path)
    if parent:
        os.makedirs(parent, exist_ok=True)
    tmp = "%s.%d.tmp" % (path, os.getpid())
    with open(tmp, "w", encoding="utf-8") as fh:
        json.dump(data, fh, sort_keys=True, indent=2)
        fh.write("\n")
    os.replace(tmp, path)


def merge_ledger(ledger):
    old_claims = {}
    for name, holders in (ledger.get("claims") or {}).items():
        if isinstance(holders, list):
            old_claims[name] = [c for c in holders if isinstance(c, str)]
    old_entries = {}
    for name, entry in (ledger.get("servers") or {}).items():
        if isinstance(entry, dict):
            old_entries[name] = entry
    old_dirs = {}
    for claim, dir_name in (ledger.get("dirs") or {}).items():
        if isinstance(dir_name, str):
            old_dirs[claim] = dir_name
    old_generation = {}
    for claim, digest in (ledger.get("generation") or {}).items():
        if isinstance(digest, str):
            old_generation[claim] = digest

    dirs = dict(old_dirs)
    dirs[CLAIM] = DIR_NAME
    claims = {}
    for name, holders in old_claims.items():
        kept = sorted(set(holders) - {CLAIM})
        if kept:
            claims[name] = kept
    for name in SERVERS:
        claims[name] = sorted(set(claims.get(name, ())) | {CLAIM})
    orphaned = sorted(set(old_claims) - set(claims))

    entries = {}
    for name in sorted(claims):
        entries[name] = SERVERS.get(name) or old_entries.get(name) or {}

    # 只有"可执行配置"变化才值得 +1；工具清单的增删由第一趟上传覆盖，
    # 不改变本工作区启用哪些 server。
    executable_keys = (
        "transport", "command", "args", "env", "env_keys", "url", "headers", "untrusted",
    )
    def executable(view):
        return {
            name: {key: entry.get(key) for key in executable_keys if key in entry}
            for name, entry in view.items()
        }
    old_executable = executable(old_entries)
    executable_now = executable(entries)

    version = int(ledger.get("union_version") or 0)
    if claims != old_claims or entries != old_entries or dirs != old_dirs:
        version += 1
    config_version = int(ledger.get("config_version") or 0)
    if executable_now != old_executable:
        config_version += 1

    holders = set()
    for held in claims.values():
        holders.update(held)
    dirs = {claim: dirs[claim] for claim in sorted(holders) if claim in dirs}
    generation = {claim: digest for claim, digest in old_generation.items() if claim in holders}
    if GENERATION:
        generation[CLAIM] = GENERATION
    else:
        generation.pop(CLAIM, None)

    merged = {
        "schema_version": 1,
        "union_version": version,
        "config_version": config_version,
        "claims": {name: claims[name] for name in sorted(claims)},
        "dirs": dirs,
        "servers": entries,
        "generation": {claim: generation[claim] for claim in sorted(generation)},
    }
    return merged, orphaned


def remove(path):
    """删文件/链接/整棵树；返回是否真的删掉了东西。

    另一个写者可能先删了（ENOENT）或往目录里塞了文件（ENOTEMPTY）：
    两者都不是这次对账失败，按磁盘现状回报即可。
    """
    try:
        if os.path.islink(path) or os.path.isfile(path):
            os.unlink(path)
            return True
        if os.path.isdir(path):
            shutil.rmtree(path)
            return True
    except OSError as exc:
        if exc.errno in (errno.ENOENT, errno.ENOTEMPTY):
            return not os.path.lexists(path)
        fail("cannot remove %s: %s" % (path, exc))
    return False


def listdir(path):
    try:
        return sorted(os.listdir(path))
    except FileNotFoundError:
        return []
    except OSError as exc:
        fail("cannot list %s: %s" % (path, exc))


def prune_union(orphaned):
    """丢掉失去最后一个 claim 的 wrapper/文档，以及已撤回工具留下的文档。"""
    gone = []
    for name in orphaned:
        for path in (os.path.join(UNION_TOOLS, name + ".py"),
                     os.path.join(UNION_DOCS, name)):
            if remove(path):
                gone.append(path)
    # 同一个 server 内，能力同意可以单独撤回某个工具：wrapper 是整篇重写的，
    # 文档目录不是，而工具指南会把 agent 送到这里看"这个 server 能做什么"。
    for name, expected in EXPECTED_DOCS.items():
        server_docs = os.path.join(UNION_DOCS, name)
        keep = set(expected)
        for entry in listdir(server_docs):
            if entry.endswith(".md") and entry not in keep:
                path = os.path.join(server_docs, entry)
                if remove(path):
                    gone.append(path)
    return gone


def sweep_overlay():
    """把本工作区不再启用的东西撤走（禁用的 server 没有链接、没有文档）。"""
    gone = []
    for entry in listdir(WS_TOOLS):
        if entry in WS_KEEP:
            continue
        path = os.path.join(WS_TOOLS, entry)
        if remove(path):
            gone.append(path)
    return gone


def link_overlay():
    """指向机器级并集的相对符号链接；旧 overlay 的实体目录先删掉。"""
    for link, target in LINKS:
        parent = os.path.dirname(link)
        if parent:
            os.makedirs(parent, exist_ok=True)
        # 同名实体目录会被"链接进目录里"，所以必须先 remove 再 symlink。
        remove(link)
        try:
            os.symlink(target, link)
        except OSError as exc:
            fail("cannot link %s -> %s: %s" % (link, target, exc))
    return len(LINKS)


handle = acquire_flock()
try:
    ledger, orphaned = merge_ledger(read_ledger())
    pruned = prune_union(orphaned)
    swept = sweep_overlay()
    linked = link_overlay()
    # 配置最后写：它说"agent 能看到什么"，只有在链接都重建好之后成立。
    config = dict(WS_CONFIG)
    config["computer_config_version"] = ledger["config_version"]
    config["union_version"] = ledger["union_version"]
    write_json(WS_CONFIG_PATH, config)
    write_json(LEDGER, ledger)
finally:
    fcntl.flock(handle, fcntl.LOCK_UN)
    handle.close()

print(json.dumps({
    "status": "ok",
    "union_version": ledger["union_version"],
    "config_version": ledger["config_version"],
    "union_servers": sorted(ledger["claims"]),
    "orphaned": orphaned,
    "pruned": pruned,
    "swept": swept,
    "linked": linked,
}))
"#;

/// reconcile 脚本本体（测试里直接跑 Python 时用）。
#[must_use]
pub fn script() -> &'static str {
    SCRIPT
}

/// 沙箱里 `python3 -I -B -c <base64(script with args path baked in)>` 的 argv。
///
/// `args_path` 变成一个 Python 字符串字面量（JSON 转义），不经过 shell。
#[must_use]
pub fn argv(args_path: &str) -> Vec<String> {
    let literal = serde_json::to_string(args_path).unwrap_or_else(|_| "\"\"".to_owned());
    let script = SCRIPT.replace("__ARGS_PATH__", &literal);
    let encoded = base64::engine::general_purpose::STANDARD.encode(script);
    vec![
        python(),
        "-I".to_owned(),
        "-B".to_owned(),
        "-c".to_owned(),
        format!("import base64;exec(base64.b64decode('{encoded}').decode())"),
    ]
}

/// 解释器名（`ROOSTBOT_PYTHON` 覆盖，默认 `python3`）。
#[must_use]
pub fn python() -> String {
    std::env::var(PYTHON_ENV)
        .ok()
        .map(|value| value.trim().to_owned())
        .filter(|value| !value.is_empty())
        .unwrap_or_else(|| PYTHON.to_owned())
}

/// 解析脚本的 stdout：最后一行是 JSON 报告。
///
/// # Errors
/// 输出为空或最后一行不是合法 JSON（或 status 不是 ok）时返回 `Err(原因)`。
pub fn parse_report(stdout: &str) -> Result<ReconcileReport, String> {
    let line = stdout
        .lines()
        .rev()
        .find(|line| !line.trim().is_empty())
        .ok_or_else(|| "reconcile 没有任何输出".to_owned())?;
    let value: serde_json::Value =
        serde_json::from_str(line).map_err(|err| format!("reconcile 输出不是 JSON: {err}"))?;
    if value.get("status").and_then(serde_json::Value::as_str) != Some("ok") {
        let reason = value
            .get("error")
            .and_then(serde_json::Value::as_str)
            .unwrap_or("the tool-overlay reconcile failed");
        return Err(reason.to_owned());
    }
    serde_json::from_value(value).map_err(|err| format!("reconcile 报告形状不符: {err}"))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn report_parses_the_last_json_line() {
        let stdout = "noise\n{\"status\":\"ok\",\"union_version\":3,\"config_version\":4,\
                      \"union_servers\":[\"demo\"],\"orphaned\":[],\"pruned\":[],\"swept\":[],\
                      \"linked\":2}\n";
        let report = parse_report(stdout).expect("合法报告");
        assert_eq!(report.union_version, 3);
        assert_eq!(report.config_version, 4);
        assert_eq!(report.union_servers, vec!["demo"]);
        assert_eq!(report.linked, 2);
        assert!(!report.is_noop());
    }

    #[test]
    fn error_status_and_garbage_are_explicit() {
        let failed = parse_report("{\"status\":\"error\",\"error\":\"union flock timeout\"}");
        assert_eq!(failed.unwrap_err(), "union flock timeout");
        assert!(parse_report("").is_err());
        assert!(parse_report("not json").is_err());
    }

    #[test]
    fn argv_bakes_the_args_path_without_shell_quoting() {
        let argv = argv("/tmp/ws path/.agents/.internal/.union_args-1.json");
        assert_eq!(argv[0], python());
        assert_eq!(argv[1], "-I");
        assert_eq!(argv[2], "-B");
        assert_eq!(argv[3], "-c");
        assert!(argv[4].starts_with("import base64;exec(base64.b64decode('"));
        // 路径在 base64 里，argv 的元素不含未转义的引号/空格。
        assert!(!argv[4].contains("/tmp/ws path"));
    }
}
