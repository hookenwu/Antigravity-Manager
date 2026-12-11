# Cross-Family Quota Fallback (Gemini → Claude)

状态：fork 特性，默认关闭。适用于「客户端把模型 ID 写死为 Gemini，但订阅的 Gemini
周额度已耗尽、同一订阅内 Claude/3P 额度仍可用」的场景。

## 行为

1. 请求进入 handler 后、模型门禁（Model Gate）之前，做**唯一一次**路由决策。
2. 仅当以下条件同时成立时，把请求体（或 Gemini 原生 URL 中的模型名）改写为 Claude：
   - 功能开关打开，且模型命中白名单（glob，大小写不敏感）；
   - 该模型在号池中**已知**（有授权或配额桶），且其**自身**剩余配额 < `min_quota_percent`；
   - 请求体不含目标家族无法承载的内容：视频、音频、Google 专有工具
     （googleSearch / urlContext / codeExecution）、或 `max_output_tokens` 超过目标模型上限；
   - 候选链中第一个 **Claude** 模型在池中有授权且配额充足。
3. 改写后，门禁、档位路由、账号调度、协议 mapper 全部按普通 Claude 请求处理，
   因此：一次请求只有一次上游调用，不会重试、不会重复计费。
4. 额度恢复（精确 per-model 配额 > 阈值）后，下一次请求自动回到原 Gemini 模型，无状态残留。

任何不确定（功能关闭、模型不在白名单、额度数据缺失、目标无授权、能力不匹配）都
**保持原模型**，行为与未打补丁时完全一致。

## 配置

持久化在 `gui_config.json` → `proxy.cross_family_fallback`：

```json
{
  "proxy": {
    "cross_family_fallback": {
      "enabled": true,
      "whitelist": ["gemini-4-hydrogen*", "gemini-4-neon*", "gemini-3.8-flash*"],
      "target_chain": ["claude-sonnet-5-5", "claude-opus-5-5"],
      "min_quota_percent": 1,
      "require_capability_match": true
    }
  }
}
```

读取发生在每个请求上，因此修改 `gui_config.json` 后**无需重启**即可生效。

环境变量覆盖（优先级高于配置文件，便于灰度/回滚）：

| 变量 | 说明 |
|---|---|
| `ABV_CROSS_FAMILY_ENABLED` | `1/true/yes/on` 开启，其他值关闭 |
| `ABV_CROSS_FAMILY_WHITELIST` | 逗号分隔的 glob 白名单 |
| `ABV_CROSS_FAMILY_CHAIN` | 逗号分隔的 Claude 候选链 |
| `ABV_CROSS_FAMILY_MIN_QUOTA` | 触发降级的最小剩余百分比（默认 1，即 0% 触发） |

## 观测

成功降级会写一条应用日志与一条 tracing：

```
[CrossFamily] fallback gemini-4-hydrogen -> claude-sonnet-5-5
  (protocol=openai, reason=requested_family_quota_exhausted, requested_quota=0%)
```

请求日志中 `model` 仍是客户端原始 ID，`mapped_model` / `upstream_model` 为 Claude，
两者不一致就是本次请求发生了降级。

## 回滚

1. 最快：`ABV_CROSS_FAMILY_ENABLED=0` 或把 `enabled` 改回 `false`（下一请求即生效）。
2. 镜像回滚：`docker compose` 镜像 tag 指回 `lbjlaq/antigravity-manager:v5.0.4`。

## 边界

- 只支持 Gemini → Claude；不会把 Claude 请求改到 Gemini（能力矩阵不对称，风险更高）。
- 不处理生图/embedding 模型（`*image*`、`nano-banana*`、`imagen*`、`*embed*`）。
- 不做流中断后的重生成；降级只发生在请求开始前。
- 不绕过任何上游额度：消耗的是同一订阅内 Claude/3P 的合法配额。
