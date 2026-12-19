# OpenWrt FTTR

包含 H3C HM2004-DU、FiberHome AN4475-G2/G1A 与 Tianyi TYFZA1 FTTR 驱动和用户态控制器的 OpenWrt feed。
源码仓库：<https://github.com/LazuliKao/openwrt-fttr>

## 仓库结构

- `h3c-fmcs/`：内核驱动、FPGA 初始化、PLOAM/OMCI/GEM 通道及驱动测试。
- `h3c-fmcs-firmware/`：H3C HM2004-DU Micro-OLT FPGA 固件包（`FTTR_TOP.sbit`）。
- `fiberhome-fsl/`：FiberHome AN4475-G2 FSL 内核驱动，经独占 SPI 通道提供有界收发（FSL 协议与光控策略在 `fttr/` 用户态实现）。
- `tyfza1-cane-fpga/`：Tianyi TYFZA1 Cane 2.5G FTTR FPGA 内核驱动（MDIO Clause-22 寄存器透传、DW-SPI0 bitstream 加载、GPIO reset/状态控制、nvmem 校表回读），依赖 `TARGET_rtl9617c`；GPON/SerDes/光控策略全部在 `fttr/` 用户态实现。
- `fttr/`：Rust FTTR 控制器 `fttrd`、CLI 工具 `fttrctl`、多厂商设备适配与可裁剪 ACS（用户态源码位于 `fttr/src/src/`）。

---

## 快速接入（PonWrt）

### 1. 添加 Feed 并编译

在 OpenWrt 的 `feeds.conf.default` 或自定义 `feeds.conf` 中加入：

```text
src-git fttr https://github.com/LazuliKao/openwrt-fttr.git
```

在 PonWrt 根目录执行：

```sh
./scripts/feeds update fttr
./scripts/feeds install -a -p fttr
make defconfig
make package/feeds/fttr/h3c-fmcs/compile V=s
make package/feeds/fttr/fiberhome-fsl/compile V=s
make package/feeds/fttr/tyfza1-cane-fpga/compile V=s
make package/feeds/fttr/openwrt-fttr/compile V=s
```

默认配置随目标平台自动选择：`TARGET_rtl9617c` 默认选 TYFZA1；`TARGET_airoha_an7581` 按设备 profile（`TARGET_DEVICE_*` 符号）在 H3C 与 FiberHome 之间二选一。三个后端由 `choice` 互斥，`make menuconfig` 中表现为一个 `=y`、其余 `=n`：

``` sh
# TYFZA1 目标（rtl9617c）
CONFIG_FTTR_PLATFORM_H3C_HM2004_DU=n
CONFIG_FTTR_PLATFORM_TIANYI_TYFZA1=y

# HM2004-DU 目标
CONFIG_FTTR_PLATFORM_TIANYI_TYFZA1=n
CONFIG_FTTR_PLATFORM_H3C_HM2004_DU=y

# AN4475-G2 目标（airoha_an7581）
CONFIG_FTTR_PLATFORM_H3C_HM2004_DU=n
CONFIG_FTTR_PLATFORM_FIBERHOME_AN4475_G2=y
```

### 2. LuCI 管理界面（独立仓库）

LuCI 包由 [luci-app-fttr](https://github.com/LazuliKao/luci-app-fttr) 独立维护，OpenWrt 包位于其 `package` 分支，可直接作为 feed（`src-git ...;package`）或克隆到 `package/` 下编译：

```sh
git clone --single-branch --branch package https://github.com/LazuliKao/luci-app-fttr.git package/luci-app-fttr
make defconfig
make package/luci-app-fttr/compile V=s
```

### 3. 下行光校准

- **HM2004-DU**：使用 [AN75XX-factory](https://github.com/qwe-qaq/AN75XX-factory) 从原厂备份导入后导出 1MB `factory` 分区刷入，或导出校准数据后在本插件校准页上传应用。
- **AN4475-G2**：使用 [AN75XX-factory](https://github.com/qwe-qaq/AN75XX-factory) 从原厂备份导入后导出 2MB `factory` 分区刷入。
- **TYFZA1**：校表来自 DTS nvmem cell `bosa_olt_calibration`（`ubi_factory+0x4800`），用户态按 XOR 校验格式自动加载；支持 `UX3326S` / `GN25L99` / `TSO40201` 三种 BOSA 芯片。校表缺失时回退到内置 UX3326S 默认表（强制 `reg 0x04 = 0`）。

---

## 编译选项与开发指南

### OpenWrt 编译配置与 Cargo Features

| OpenWrt 配置 | Cargo feature | OpenWrt 默认 | Cargo 默认 | 状态 |
| --- | --- | --- | --- | --- |
| `CONFIG_FTTR_PLATFORM_H3C_HM2004_DU` | `platform-h3c-hm2004-du` | ✅（choice） | ✅ | 依赖 H3C FMCS 驱动 |
| `CONFIG_FTTR_PLATFORM_FIBERHOME_AN4475_G2` | `platform-fiberhome-an4475-g2` | ✅（choice） | ❌ | 依赖 `fiberhome-fsl` 驱动 |
| `CONFIG_FTTR_PLATFORM_TIANYI_TYFZA1` | `platform-tianyi-tyfza1` | ✅（choice） | ❌ | Cane 2.5G FPGA + UMM1001M ASIC；依赖 `tyfza1-cane-fpga` kmod + `ip-full` |
| — | `all-platforms` | — | ❌ | Cargo 聚合 feature |

> 三个平台后端由 `choice` 互斥：`TARGET_rtl9617c` 默认选 TYFZA1，`TARGET_airoha_an7581` 按 `TARGET_DEVICE_*` 符号选 H3C 或 FiberHome，其余默认 H3C HM2004-DU。`make menuconfig` 可手动切换；一次只编译一个设备 profile 时此模型最干净。多 profile 同 target 一次编译需拆包变体。

#### 下联 ONU 适配与服务

| OpenWrt 配置 | Cargo feature | OpenWrt 默认 | Cargo 默认 |
| --- | --- | --- | --- |
| `CONFIG_FTTR_DEVICE_HL202` | `device-hl202` | ✅ | ✅ |
| `CONFIG_FTTR_DEVICE_HWTC` | `device-hwtc` | ✅ | ❌ |
| `CONFIG_FTTR_DEVICE_STAR` | `device-star` | ✅ | ❌ |
| `CONFIG_FTTR_DEVICE_ZTE` | `device-zte` | ✅ | ❌ |
| `CONFIG_FTTR_DEVICE_SCTY` | `device-scty` | ✅ | ❌ |
| `CONFIG_FTTR_DEVICE_FIBERHOME` | `device-fiberhome` | ✅ | ❌ |
| `CONFIG_FTTR_DEVICE_REALTEK` | `device-realtek` | ✅ | ❌ |
| `CONFIG_FTTR_DEVICE_UMZQ` | `device-umzq` | ✅ | ❌ |
| `CONFIG_FTTR_DEVICE_CMIOT` | `device-cmiot` | ✅ | ✅（仅未验证 CWMP 候选） |
| `CONFIG_FTTR_ACS` | `acs` | ✅ | ❌ |
| `CONFIG_FTTR_ACS_BRIDGE` | `acs-bridge` | ✅（依赖 ACS） | ❌ |
| `CONFIG_FTTR_MQTT` | `mqtt` | ✅ | ✅ |
| `CONFIG_FTTR_MQTT_BRIDGE` | `mqtt-bridge` | ✅（依赖 MQTT） | ✅ |
| `CONFIG_FTTR_NPU` | `npu` | ✅ | ✅ |
| `CONFIG_FTTR_MIMALLOC` | `allocator-mimalloc` | ✅ | ❌ |

> `CONFIG_FTTR_NPU` 需要 HM2004-DU 或 AN4475-G2 平台，两者分别依赖 `airoha-en7581-npu-firmware` 与 `airoha-en7581-mt7996-npu-firmware`。

### Workspace 测试与诊断工具

`fttr/src/Cargo.toml` 为 workspace 根，`fttrd` 和 `fttrctl` 分别属于根包和 `fttrctl` 包。在 `fttr/src` 目录执行主机测试：

```sh
cargo test --locked --workspace --features fttr-api/codegen
cargo test --locked --lib --no-default-features --features platform-h3c-hm2004-du,all-devices,acs,mqtt,npu
cargo test --locked --lib --no-default-features --features platform-fiberhome-an4475-g2,all-devices,acs,mqtt
cargo check --locked --all-targets --no-default-features --features all-platforms,all-devices,acs,mqtt,npu,diagnostics
```

### 调试编译

`debug` feature 聚合所有设备适配、服务和诊断工具（`all-devices,acs,acs-bridge,mqtt,mqtt-bridge,npu,diagnostics`），搭配平台 feature 使用。

```sh
cargo zigbuild --profile dev --locked --target aarch64-unknown-linux-musl --features debug,platform-fiberhome-an4475-g2 --bin fttrd
```

### Windows Rust 交叉编译

在 `fttr/src` 中使用已安装的 Rust target、Zig 和 `cargo-zigbuild`（内核驱动与完整固件仍需 Linux OpenWrt 环境）：

```powershell
$previous = $env:RUSTFLAGS
try {
    $env:RUSTFLAGS = '-C target-feature=-crt-static -C link-arg=-dynamic'
    cargo zigbuild --release --locked --target aarch64-unknown-linux-musl --no-default-features --features platform-h3c-hm2004-du,all-devices,acs,acs-bridge,mqtt,mqtt-bridge,npu,allocator-mimalloc --bin fttrd
    cargo zigbuild --release --locked -p fttrctl --target aarch64-unknown-linux-musl --no-default-features --features platform-h3c-hm2004-du,all-devices,acs,mqtt,npu --bin fttrctl
} finally {
    $env:RUSTFLAGS = $previous
}
```

产物位于 `fttr/src/target/aarch64-unknown-linux-musl/release/`。编译 AN4475-G2 产物时，将 features 中的 `platform-h3c-hm2004-du` 替换为 `platform-fiberhome-an4475-g2`。

### LuCI SDK 生成

在仓库根目录执行 `fttr-sdk` 生成或校验前端接口定义（通过 `--out-dir` 指定目标路径）：

```sh
cargo run --locked --manifest-path fttr/src/crates/fttr-api/Cargo.toml --features codegen --bin fttr-sdk -- --generate --out-dir <OUT_DIR>
cargo run --locked --manifest-path fttr/src/crates/fttr-api/Cargo.toml --features codegen --bin fttr-sdk -- --check --out-dir <OUT_DIR>
```

---

## 开源协议

- `fttr/` 及仓库根目录通用内容采用 [Apache-2.0](LICENSE)（见 [fttr/LICENSE](fttr/LICENSE)）。
- `h3c-fmcs/` 内核驱动与配套测试代码采用 [GPL-2.0-only](h3c-fmcs/LICENSE)。
- `fiberhome-fsl/` 内核驱动采用 [GPL-2.0-only](fiberhome-fsl/LICENSE)。
- `tyfza1-cane-fpga/` 内核驱动采用 [GPL-2.0-only](tyfza1-cane-fpga/LICENSE)。
