# ds-200m

按需查询 deepseek-v4.1-flash 的每日 2 亿 token 配额：不用常驻进程，退出 CodeBuddy 后在终端跑一次即可。

## 安装

```bash
cargo install --path .
```

## 用法

```bash
ds-200m                 # 当前窗口：已用、剩余、明细、重置倒计时
ds-200m --json          # 给脚本用
ds-200m --limit 200m    # 改上限（支持 200m / 2b / 200_000_000）
ds-200m --model deepseek-v4.1-flash
```

输出示例：

```
  deepseek-v4.1-flash · 每日 2 亿
  ──────────────────────────────────────────────────────────────
  剩余  187.66M
  ██░░░░░░░░░░░░░░░░░░░░░░░░░░░░░░░░░░░░░░                 6.17%
  已用  12.34M / 200.00M                                官方 6%
  窗口  01-01 09:00 → 01-02 09:00                      剩 18h24m
  明细  88 次 · 输入 12.21M(缓存 11.87M/97.2%) · 输出 131.4k
```

`--json` 额外输出 `cache_hit_percent`（缓存占输入百分比，无输入时为 `null`）。

颜色通过 anstyle / anstream 自动适配 TTY 和 `NO_COLOR`；管道或重定向时自动去掉 ANSI。

## 数据口径

- 扫描 ~/.codebuddy/projects/**/*.jsonl（最近 48 小时，含 subagents/）。
- 用量取每条模型响应的 providerData.usage.totalTokens，即输入（含 cache read）+ 输出。
- 窗口边界取 providerData.rawUsage.quota.reset_at：窗口内首次调用 + 24h。
- 官方 是 provider 返回的整数百分比，只作交叉校验；精确值以本地累计为准。
- 只统计本机 CodeBuddy 会话；跨机器或直接调用 API 的用量不包含在内。
