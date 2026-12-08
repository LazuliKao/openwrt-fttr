# UNP720Z（九联 UMZQ）FTTR 适配完整总结

> 整理日期：2026-12-07　|　代码基线：主工作区 HEAD `c6192f6`，现场固件基线 `cbcf130`
> 项目路径：本次已整体迁移到 `D:/develop/Github/openwrt/fttrpon/`（旧路径 `D:/develop/Github/fttrpon/` 现为空目录，证据文件随项目迁移到了新路径下，并未丢失）
> 本文是把此前分散在 `.fttr_evidence/`、`.workbuddy/memory/` 和对话过程中的信息重新汇总成的一份自包含交接文档。

---

## 0. 结论速览

- 在不新建独立模块、不修改 HL202 等既有设备规则的前提下，把 UNP720Z 做成了**三个下拉项中的独立选项**：OMCI 适配器 `umzq`、ACS 引导 `omci-acs`、业务配置 `unp720z-cm`。
- 设备厂商是**九联（UMZQ）**，不是中兴；命名已从早期的 `zxic` 全量改为 `umzq` / `UMZQ`。
- 型号身份**只按 ProductClass `UNP720Z` 匹配，不核对 SN**，同型号任意设备通用。
- 收发光 0 dB 已修复：OMCI ME263 恒为 `0000`，改用 CWMP `X_CMCC_GponInterfaceConfig` 只读采样并按 SFF-8472 换算，实测 Rx ≈ −14.4 dBm、Tx ≈ +2.2 dBm。
- 主猫现场已部署并验收：两台 ONU 均 O5、光口 ENABLED、UNP720Z `association_verified`、management `ready/online`。
- 待提交代码：32 个适配文件已三方合并进主工作区并暂存，`--bin` 与 `--tests` 交叉编译均通过。**但当前暂存区另有 33 个 `out/` 构建产物文件（含 `fttr.zip` 与源码副本）被误暂存，提交前必须剔除**（见第 6 节）。

---

## 1. 需求与关键决策

| 时间 | 事项 | 结论 |
| --- | --- | --- |
| 11-24 前 | 新光猫 UNP720Z 适配 | 必须复用固件已有模板机制（omci_adapter / bootstrap_adapter / provisioning_adapter），不另起独立大模块，不动通用规则 |
| 11-24 | 用户纠正 | 只按型号适配，**SN 不参与**；适配项要做成独立下拉选项 |
| 11-24 | MQTT | 选择"先只读可行性调查"；后确认是 HL202 专有，原厂固件无 MQTT 对象，**本项目不再处理** |
| 11-25 | Wi-Fi | 用户手动同步并确认成功（业务配置选 `unp720z-cm`），代理不再写光猫 |
| 11-25 | WAN 误删事故 | `3_OTHER_B_VID_50` 被全量对账删除；用户明确**不用恢复**（原则只保留 TR069 与 INTERNET），随后加了 WAN 清点门控 |
| 11-25 | 收发光全 0 dB | 定位为 OMCI ME263 返回 `0000`，改用 CWMP 只读参数兜底 |
| 11-25 晚 | 命名纠正 | 设备是九联不是中兴，`zxic` → `umzq` 全量替换（feature、Makefile、适配器 ID、目录、枚举、注释） |
| 11-25 20:xx | 型号规则再纠正 | 删除 CWMP serial 与光 SN 相等校验，`matches_cwmp(product_class)` 只认 `UNP720Z` |
| 11-25 20:4x | 现场同步 | 主猫 UCI `omci_adapter` 改为 `umzq`、二进制换为动态链接版，只读 plan 核对后恢复 `mode=auto` |

**明确不做的三件事**：MQTT 不管、被删的 `3_OTHER_B_VID_50` 不恢复、不对光猫做任何写操作（仅 Wi-Fi 由用户手动完成）。

---

## 2. 代码改动清单（32 个文件，均在主工作区暂存）

完整补丁：`.build/unp720z-model-template.patch`（基于 `cbcf130`），另有 `.build/me340-fix.patch`、`.build/unp720z-identity.patch` 为早期阶段补丁。

### 2.1 型号与下拉项（核心）

| 文件 | 变化 |
| --- | --- |
| `devices/umzq/mod.rs`（新） | UMZQ 厂商分发：型号匹配、`umzq` OMCI 适配器、ME340 "出厂 unlocked" 只对它生效、自动选择、CWMP 身份规则、光功率 CWMP 源声明 |
| `devices/umzq/unp720z/mod.rs`（新） | 型号身份：仅厂商码 `UMZQ` + ProductClass `UNP720Z`，**不按 SN 核对** |
| `devices/umzq/unp720z/cwmp.rs`（新） | `unp720z-cm` 契约：WAN `Unverified`、WLAN `Supported`；WLAN 1–4 = 2.4G、5–8 = 5G；用 `Enable` / `SSIDAdvertisementEnabled`（而非通用契约的 `RadioEnabled` / `BeaconAdvertisementEnabled`）；TR-181 词法；CWMP 光功率参数名 |
| `devices/mod.rs` | 注册 `umzq` 家族、`Adapter::Umzq`、capabilities/status/verification/configure、显式与自动选择、光功率源查询 |
| `adapters/omci.rs` | OMCI 适配器下拉新增 `umzq`（UMZQ UNP720Z） |
| `controller/management.rs` | ME340 门控参数化：通用规则恢复基线，只有 `umzq` 额外接受 unlocked 未绑定 |
| `devices/generic/service.rs` | 增加带管理门控的通用桥接入口；既有包装保持默认 locked 行为 |
| `fttr/src/Cargo.toml` | `device-umzq` feature，加入 `all-devices` |
| `fttr/Makefile` | `CONFIG_FTTR_DEVICE_UMZQ` 配置项、依赖与 feature 映射 |

### 2.2 CWMP 契约与发现

| 文件 | 变化 |
| --- | --- |
| `cwmp/contract.rs` | `ValueKind::Int`；`WlanContract` 增加 `radio_enabled` / `advertisement` 与 `TR098_WLAN` 默认值 |
| `cwmp/vendor/cm_mark.rs`（新） | `X_CMCC_*Mark` 字段的候选契约（只读候选，不可写） |
| `cwmp/vendor/{cm,cu,ct,hw}.rs`、`mod.rs` | 使用 `TR098_WLAN`、注册候选；原参数名不变并有回归测试锁定 |
| `cwmp/discovery.rs` | 型号特化接入；`int` 类型证据；候选名区分测试 |
| `cwmp/registry.rs` | 注册 `unp720z-cm`；契约 id 唯一与 WLAN 参数名回归测试 |
| `cwmp/runtime.rs` | 发现流程接受 `xsd:int` |
| `cwmp/codec.rs` | 布尔回读兼容 `TRUE/FALSE` 与 `1/0` |
| `cwmp/compiler.rs` | WLAN 字段按契约参数名生成；完整路径去重；VLAN/优先级按字段类型写 `int` |

### 2.3 写入安全门控（WAN 误删事故修复）

| 文件 | 变化 |
| --- | --- |
| `provisioning/controller/scheduler.rs` | `wan_full_sync()`：**只有契约声明 `wan: Supported` 才允许 WAN 清点/清理**；Wi-Fi 清理仍用操作级标志，行为不变；新增门控单测 |
| `provisioning/model.rs`、`parameters.rs`、`wifi.rs` | `int` 参数类型、布尔回读兼容（与契约层配套） |

### 2.4 光功率显示修复

| 文件 | 变化 |
| --- | --- |
| `controller/telemetry/optical.rs`（新） | 只读 CWMP 光模块采样器：全局单例、120 s 间隔、按光 SN 从 ACS 设备登记解析真实 `cwmp_id`（UCI 里只有 `pending:`）、分批 GetParameterValues、SFF-8472 0.1 µW → dBm、仅缓存新鲜样本；3 条单测 |
| `controller/telemetry.rs`、`poll.rs` | OMCI ME263 为 0 或缺失时，用该型号的光模块样本替换 Rx/Tx 与证据来源；其它设备无样本，行为不变 |
| `provisioning/mod.rs` | 向 controller 暴露只读 `load_config()`；移除无使用者的 `uci_words` 导出 |
| `devices/umzq/unp720z/cwmp.rs` | 光功率 CWMP 参数名常量 |

### 2.5 其它设备的编译兼容（无行为变化）

`devices/hl202/cwmp.rs`、`devices/hwtc/cwmp.rs`、`devices/zte/g1612/cwmp.rs`：补齐新增的 `WlanContract` 字段，值与原硬编码完全相同；回归测试锁定其它契约参数名不变。

### 2.6 三处合并冲突的处理原则

1. `fttr/Makefile`：保留上游 FiberHome 平台的 NPU 条件，加入 `device-umzq` 映射。
2. `controller/management.rs`：保留上游 `ensure_auth_association_supported`（现场 UCI 未配置 `acs_username`，不阻塞 ME340），加入 `StartState`。
3. `provisioning/mod.rs`：无平台 gate 导出 `load_config` 给光功率采样器。

**`luci-app-fttr` 无改动**：型号与业务配置下拉由后端 capabilities 与契约注册表提供，前端无需改。11-24 的 `gateway_remote*`（含 `tests.rs`）和 `remote.tsx/css` 改动已剔除，完整备份在 `.fttr_rollback/20261125-162831/local/{openwrt,luci}-cleanup-backup-20261125/`。

---

## 3. 现场状态

### 3.1 主猫 192.168.150.1（root）

- 部署二进制（11-25 20:42）：`fttrd` md5 `faafcca8b0bcd375e9a8177270aca310`，`fttrctl` md5 `e1d069f334865799148f87ecea29ce3c` —— `cbcf130` 基线 + UNP720Z 适配 + 光功率修复，`umzq` 命名、型号规则不核对 SN、**动态链接 musl**。
- UCI：`fttr.provisioning.mode=auto`；UNP720Z（`fttr.cfg0d0f15`）`omci_adapter=umzq`、`bootstrap_adapter=omci-acs`、`provisioning_adapter=unp720z-cm`；HL202 配置未动。
- 只读 plan（operation 1，`mode=manual`）确认 items 只有 2 个 Wi-Fi 项，`wan_lifecycle` 为空、**无 WAN 清理请求**，之后已恢复 `auto`。
- 验收：两台 ONU 均 O5（UNP720Z `O5 (protocol confirmed)`、HL202 `O5`），`tx_enabled=true`、`hardware_ready=true`；UNP720Z `cwmp_id=F09CD7:UNP720Z:UMZQ0004A18D`、`association_verified`、management `ready/online`。
- 光功率实测（只读 CWMP，11-25 18:45）：Rx `362`（0.1 µW）→ **−14.41 dBm**，Tx `16557` → **+2.19 dBm**；状态页证据来源显示 `CWMP GET X_CMCC_GponInterfaceConfig`，OMCI ME263 仍是 `0000`。
- 残留：`/etc/fttr/wan-owned/76f92710a8103265.json` 有一条惰性 `surplus_0` 登记（用户已确认不用管）。

### 3.2 光猫 192.168.1.1

- Wi-Fi 同步由用户手动执行并确认成功；本次光学修复只做 CWMP **只读** GetParameterValues，不写光猫。
- 只读证据：8 个 WLAN 的 SSID/Enable/BeaconType、Wi-Fi 密钥、WAN 连接与计数、CWMP 光模块参数（`RXPower=365`、`TXPower=16710`、`TransceiverTemperature=10323`、`SupplyVottage=33000`、`BiasCurrent=6275`）、Web 页面快照，在 `.fttr_rollback/20261125-162831/onu-192.168.1.1/`（含密码的 JSON 权限 0600）。
- 原厂固件无 MQTT 对象，`X_CMCC_ServiceManage.TelnetEnable=FALSE`（telnet 被拒的原因）；硬件 ZX279128S + MT7603/MT7613，512MB/256MB。

---

## 4. 关键事故与解决（避免重蹈覆辙）

| 问题 | 现象 | 根因与修复 |
| --- | --- | --- |
| WAN 误删 | `3_OTHER_B_VID_50` 被删除 | `wan:Unverified` 不阻止 WAN 清理器把 `OTHER` 判为 surplus。新增 `scheduler::wan_full_sync`，仅 `wan:Supported` 允许全量清点 |
| 收发光全 0 | 状态页 Rx/Tx 都是 0 dB | OMCI ME263 恒 `0000`；改 CWMP 只读采样 + SFF-8472 换算 |
| 采样器不触发 | 无 CWMP 请求 | UCI 的 `cwmp_id` 是 `pending:`；改为从 ACS devices 按光 SN 解析运行时 ID |
| 重复采样 | 请求翻倍 | 采样器启动了两份；改全局单例 + 120 s |
| 新基线启动失败 | `Could not load startup configuration: UCI read failed` | `c6192f6` 的 `startup_config` 严格 UCI 读取与现场配置不兼容；现场部署件仍取 `cbcf130` 基线 |
| 光口起不来 | `Failed to load libuci dynamic library`、`hardware initialization incomplete`，ONU 短时离线约 3 分钟 | 交叉编译用 `-C target-feature=-crt-static` 覆盖时丢了 `-C link-arg=-dynamic`，产出了静态 musl。**必须保留动态链接**，已用动态链接版恢复 |

**操作约定**：切换契约/适配器前必须先 `uci set fttr.provisioning.mode='manual'`，再 `fttrctl sync plan <光SN>` 只读核对，确认后再恢复 `auto`；`mode=auto` 下契约一创建就开始 apply。

---

## 5. 构建与验证记录

- 交叉编译命令（aarch64 动态 musl）：

  ```bash
  export PATH="<venv>/Scripts:<venv>/Lib/site-packages/ziglang:$PATH"
  export CARGO_TARGET_DIR="<独立 target 目录>"
  export RUSTFLAGS="-C target-feature=-crt-static -C link-arg=-dynamic"
  cd .../fttr/src
  cargo zigbuild --release --locked --target aarch64-unknown-linux-musl \
    --no-default-features \
    --features platform-h3c-hm2004-du,all-devices,acs,mqtt,npu,allocator-mimalloc \
    --bin fttrd --bin fttrctl
  # 回归测试目标：同上，末尾改为 --tests
  ```

- 主工作区待提交代码（动态链接参数）`--bin` 与 `--tests` 均 exit 0；5 个 warning 均为上游既有 dead_code。
- 保留的回归测试：WAN 清点门控、光功率换算、契约参数名/身份、型号匹配不核对 SN；此前在 `cbcf130` 验证工作树已上机通过。
- `reset_tests.rs` 的 1 个以 root 运行导致的目录权限模拟失败属既有环境差异，与本项目无关。
- Windows 主机上 `cargo check` 不可用；`zig.exe` 必须在 PATH；`.fttr_deploy.py backup` **只在首次部署前跑一次**，重复执行会覆盖原始备份。

---

## 6. 当前提交状态（重要）

- `openwrt-fttr` HEAD `c6192f6`；**32 个 UNP720Z 适配文件已三方合并并暂存**，无未暂存改动、无冲突标记，新增文件与现场验证版 MD5 一致。
- ⚠️ **当前暂存区共 65 个文件**：除上述 32 个外，还有 **33 个 `out/` 下的构建产物**（`out/fttr.zip`、`out/fttr/Makefile`、`out/fttr/src/...` 源码副本等，约 290 KB）。这是误暂存，提交前必须执行：

  ```bash
  git restore --staged out/
  ```

  并确认 `out/` 已加入 `.gitignore`，否则会把打包产物一起提交。

- 提交范围应只有 `openwrt-fttr` 的 32 个源文件；`.fttr_evidence/`、`.fttr_rollback/`、`.build/` 留在仓库外（含设备状态与可能的敏感值）。
- `luci-app-fttr` 工作区干净，无需提交。
- 尚未执行 `git commit`（需你确认后再提交）。

---

## 7. 证据与回滚文件索引（均在新路径下）

| 位置 | 内容 |
| --- | --- |
| `.fttr_evidence/change-report-2026-11-25.md` | 原修改文件与现场配置报告（本文的主要依据之一） |
| `.fttr_evidence/new-onu-adaptation-guide.md` | 新光猫适配指南（十节 checklist） |
| `.fttr_evidence/unp720z-model-template.md` | 型号模板、WAN 误删事故与只读 plan 的详细证据 |
| `.fttr_evidence/{status,sync,acs-state,mib,fttr.config}*` | 各阶段只读快照 |
| `.fttr_rollback/20261125-162831/` | 首次备份：本地两个 worktree 补丁、主猫 UCI/状态/二进制、光猫 Web 与 CWMP 只读值、`restore.py`（`--router/--local/--onu-show`、`--dry-run`） |
| `.fttr_rollback/20261125-2020/README.md` | 本次 `umzq` 变更的正确恢复点说明 |
| `.fttr_rollback/20261125-2020/router-192.168.150.1/snapshot-before.txt` | 本次部署前的只读现场快照 |
| `.workbuddy/memory/MEMORY.md`、`2026-11-2{4,5}.md` | 项目长期约定与工作日志 |

⚠️ `.fttr_deploy.py rollback` 只回到最早的**原厂固件**（`cc7da9d2…`，不含 UNP720Z 适配），不能当作本项目回滚用；正确回滚用 `.fttr_rollback/20261125-162831/restore.py` 或 `.fttr_rollback/20261125-2020/` 的快照。

---

## 8. 适配其它光猫的方法论（可复用）

1. **先取证、全程只读**：用 `.fttr_probe.py`、`.onu_web.py`、`.onu_browser.py` 收集 ACS Inform（`ProductClass` / `SerialNumber`）、数据模型参数名与类型、ME340 起始态、WAN/WLAN 结构、光功率来源；存快照后再动手。
2. **身份只按型号**：`devices/<vendor>/<model>/` 里只匹配厂商码 + ProductClass，不写 SN 特例；SN 仅作为运行时关联 ACS 设备的键。
3. **三个下拉项独立选项**：omci_adapter / bootstrap_adapter / provisioning_adapter 各加一项，不改 generic/公共规则；ME340 例外通过适配器门控参数实现。
4. **契约区分"能发现"和"能写入"**：`Supported` 才允许写；`Unverified` 只读候选。注意 `Unverified` **不**阻止 WAN 清点，必须另加 `wan_full_sync` 门控。
5. **写入前安全流程**：`mode=manual` → `fttrctl sync plan <SN>` 只读核对 items 与 `wan_lifecycle` → 确认无误后再 `auto`。
6. **Wi-Fi 参数差异**：字段级绑定参数名（`radio_enabled` / `advertisement`），TR-098 与 TR-181 词法兼容；其它厂商契约补字段但保持原值不变。
7. **收发光 0 值**：先查 OMCI ME263，若为 0 则找 CWMP/厂商私有参数；注意 SFF-8472 的 0.1 µW 换算，采样器做全局单例与低频轮询。
8. **编译/部署/回滚**：基于**设备原固件对应的源码提交**建 worktree；交叉编译保留动态 musl；只走 `stage` / `install`，不重跑 `backup`；改 UI 后用 `.fttr_ui_check.py status|sync` 浏览器实测。

**新机型 checklist**：厂商码与型号 → 三个下拉 ID → 契约 id 与能力组 → WAN/WLAN 参数名与类型 → ME340 起始态 → 光功率来源 → 只读 plan 验证 → 单测锁定参数名/门控 → 动态 musl 编译 → 快照 → 部署 → 验收（Inform/online/ready/O5）。

---

## 9. 遗留事项

- 提交前剔除 33 个 `out/` 误暂存文件（第 6 节）。
- 现场部署件仍是 `cbcf130` 基线重建版；主工作区 `c6192f6` 的合并代码虽编译通过，但因 `startup_config` 严格 UCI 读取问题**尚未部署**，若要上线需先解决该兼容性问题再走 stage/install。
- 被删的 `3_OTHER_B_VID_50` 与残留 `surplus_0` 按用户决定不处理。
- MQTT 已明确不再处理。
