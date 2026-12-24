# ds-200m

按需查询各模型的 token 配额窗口：不用常驻进程，退出 CodeBuddy 后在终端跑一次即可。默认同时看 `deepseek-v4.1-flash`（24h / 200M）和 `hy4.1-flash-free`（24h / 官方百分比）；`kimi-k3.1-pro`（5h / 5M）已内置规则，用 `--model kimi` 查看。每个模型从自己的窗口起点独立计算，互不影响。

## 安装

```bash
cargo install --path .
```

## 用法

```bash
ds-200m                              # 默认看 deepseek 和 hy4
ds-200m --model kimi                 # 只看 kimi-k3.1-pro
ds-200m --model hy4                  # 只看 hy4.1-flash-free
ds-200m --model deepseek --limit 150m
ds-200m --limit hy4.1-flash-free=10m   # 给 hy4 设一个本地估算上限
ds-200m --rules ./rules.toml         # 自定义规则集
ds-200m --json                       # 给脚本用
```

输出示例：

```
  ds-200m · 2 个模型
  ══════════════════════════════════════════════════════════════

  deepseek-v4.1-flash · 每日 2 亿
  ──────────────────────────────────────────────────────────────
  剩余  129.79M
  ██████████████░░░░░░░░░░░░░░░░░░░░░░░░░░                35.11%
  已用  70.21M / 200.00M
  窗口  12-09 19:06 → 12-10 19:06                      剩 17h18m
  明细  498 次 · 输入 69.91M(缓存 68.93M/98.6%) · 输出 299.3k

  hy4.1-flash-free · 每日额度未知
  ──────────────────────────────────────────────────────────────
  本地  25.9k
  ░░░░░░░░░░░░░░░░░░░░░░░░░░░░░░░░░░░░░░░░               官方 0%
  窗口  12-10 00:39 → 12-11 00:39                      剩 22h51m
  明细  1 次 · 输入 25.8k(缓存 0/0.0%) · 输出 11
```

`--json` 输出 `{ "models": [...] }`，每个模型一项，包含 `window_ms`、`percent_source`（`local` / `official`）、`cache_hit_percent`（缓存占输入百分比，无输入时为 `null`），以及 `limit`、`remaining`（未知额度时为 `null`）。

颜色通过 anstyle / anstream 自动适配 TTY 和 `NO_COLOR`；管道或重定向时自动去掉 ANSI。

## 规则集

默认读取 `~/.config/ds-200m/rules.toml`（`XDG_CONFIG_HOME` 优先），也可用 `--rules <路径>` 指定。文件里的条目按模型名覆盖内置窗口/额度，未命中的模型会追加到规则集；新增模型需用 `--model` 指定才会显示。

```toml
[[models]]
name = "kimi-k3.1-pro"
window = "5h"
limit = "5m"

[[models]]
name = "glm-5.4"
window = "90m"
limit = "unknown"
```

- `window`：窗口长度，支持 `s` / `m` / `h` / `d`。
- `limit`：窗口内 token 额度，支持 `5m` / `200_000_000` / 整数；`"unknown"` 表示额度未知。省略时沿用内置值，新模型默认 24h / 未知额度。
- 命令行 `--limit` 仍可临时覆盖 token 额度。

## 数据口径

- 扫描 ~/.codebuddy/projects/**/*.jsonl（全部历史，含 subagents/）；旧会话用于还原当前窗口起点，不计入当前窗口用量。
- 用量取每条模型响应的 providerData.usage.totalTokens，即输入（含 cache read）+ 输出。
- 窗口边界取 providerData.rawUsage.quota.reset_at；没有 reset_at 时用该模型首次调用时间加规则窗口，窗口过期后按下一次调用重新起算。
- **deepseek-v4.1-flash**：24h 窗口，官方 1% ≈ 2M token，本地累计除以 200M 得到百分比和剩余量，官方百分比仅作交叉校验。
- **hy4.1-flash-free**：24h 窗口，官方不公布每日 token 额度且额度会调整（实测 11 月下旬约 80M/天，12 月初约 33M/天），以官方整数百分比为准，本地 token 作明细；需要固定估算时可以加 `--limit`。
- **kimi-k3.1-pro**：5h 窗口，额度按 5M token 估算（429 前累计 5.03M；提示的重置时间 = 首次调用 + 5h），本地累计为准。
- 只统计本机 CodeBuddy 会话；跨机器或直接调用 API 的用量不包含在内。
