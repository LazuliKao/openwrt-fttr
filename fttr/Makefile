include $(TOPDIR)/rules.mk

PKG_NAME:=openwrt-fttr
PKG_VERSION:=0.1.0
PKG_RELEASE:=9
PKG_LICENSE:=Apache-2.0
PKG_URL:=https://github.com/LazuliKao/openwrt-fttr/tree/main/fttr

PKG_BUILD_PARALLEL:=1
PKG_CONFIG_DEPENDS:=CONFIG_FTTR_PLATFORM_H3C_HM2004_DU CONFIG_FTTR_PLATFORM_FIBERHOME_AN4475_G2 CONFIG_FTTR_PLATFORM_TIANYI_TYFZA1 CONFIG_FTTR_PLATFORM_ZTE_ZX279201 CONFIG_FTTR_PLATFORM_ZTE_ZX279201_ZWRT CONFIG_FTTR_DEVICE_HL202 CONFIG_FTTR_DEVICE_HWTC CONFIG_FTTR_DEVICE_STAR CONFIG_FTTR_DEVICE_ZTE CONFIG_FTTR_DEVICE_SCTY CONFIG_FTTR_DEVICE_FIBERHOME CONFIG_FTTR_DEVICE_REALTEK CONFIG_FTTR_DEVICE_UMZQ CONFIG_FTTR_DEVICE_CMIOT CONFIG_FTTR_ACS CONFIG_FTTR_ACS_BRIDGE CONFIG_FTTR_MQTT CONFIG_FTTR_MQTT_BRIDGE CONFIG_FTTR_SMARTLINK CONFIG_FTTR_NPU CONFIG_FTTR_MIMALLOC

PKG_CONFIG_DEPENDS+=CONFIG_FTTR_DEVICE_BCM68252
include $(INCLUDE_DIR)/package.mk
ifneq ($(wildcard $(INCLUDE_DIR)/rust-package.mk),)
ifeq ($(CONFIG_FTTR_MIMALLOC),y)
# mimalloc must not be mixed with the shared libstd's musl allocator shim.
RUST_PREFER_DYNAMIC:=0
endif
include $(INCLUDE_DIR)/rust-package.mk
else
PKG_BUILD_DEPENDS+=rust/host
RUST_PKG_DEPENDS=$(RUST_ARCH_DEPENDS)
include $(TOPDIR)/feeds/packages/lang/rust/rust-package.mk
endif

define Package/openwrt-fttr
  SECTION:=net
  CATEGORY:=Network
  SUBMENU:=PON
  TITLE:=OpenWrt FTTR controller and device management tools
  DEPENDS:=$(RUST_PKG_DEPENDS) +libuci +uci +ubus +firewall4 +dnsmasq $(if $(CONFIG_FTTR_PLATFORM_ZTE_ZX279201),+kmod-zte-zx279201-uapi) $(if $(CONFIG_FTTR_PLATFORM_ZTE_ZX279201_ZWRT),+kmod-zte-zx279201)
endef

define Package/openwrt-fttr/description
 Pure-Rust FTTR userspace controller, optical platform management, and device adapters.
 Supports multiple downstream FTTR device vendors through compile-time selectable adapters.
endef

define Package/openwrt-fttr/config
  choice
    prompt "FTTR platform backend"
    depends on PACKAGE_openwrt-fttr

    default FTTR_PLATFORM_H3C_HM2004_DU \
      if TARGET_DEVICE_airoha_an7581_DEVICE_h3c_hm2004-du

    default FTTR_PLATFORM_FIBERHOME_AN4475_G2 \
      if TARGET_DEVICE_airoha_an7581_DEVICE_fiberhome_an4475-g2

    default FTTR_PLATFORM_TIANYI_TYFZA1 \
      if TARGET_rtl9617c

    default FTTR_PLATFORM_ZTE_ZX279201 \
      if TARGET_DEVICE_zx279133_DEVICE_zte_g7615av5 || TARGET_DEVICE_zx279133_DEVICE_zte_g7615v2 || TARGET_DEVICE_zx279133_DEVICE_zte_g7715v5

    default FTTR_PLATFORM_ZTE_ZX279201_ZWRT \
      if (TARGET_zte_zx279133_DEVICE_zte_g7615av5 || TARGET_DEVICE_zte_zx279133_DEVICE_zte_g7615av5) && !TARGET_zx279133

  config FTTR_PLATFORM_H3C_HM2004_DU
    bool "H3C HM2004-DU platform backend"
    depends on TARGET_airoha_an7581
    select PACKAGE_kmod-h3c-fmcs
    select PACKAGE_ip-full

  config FTTR_PLATFORM_FIBERHOME_AN4475_G2
    bool "FiberHome AN4475-G2 platform backend"
    depends on TARGET_airoha_an7581
    select PACKAGE_kmod-fiberhome-fsl
    select PACKAGE_ip-full

  config FTTR_PLATFORM_TIANYI_TYFZA1
    bool "Tianyi TYFZA1 platform backend (Cane 2.5G FPGA)"
    depends on TARGET_rtl9617c
    select PACKAGE_kmod-tyfza1-cane-fpga
    select PACKAGE_ip-full
    select PACKAGE_squashfs-tools-unsquashfs

  config FTTR_PLATFORM_ZTE_ZX279201
    bool "ZTE ZX279201 mini-OLT platform backend"
    depends on TARGET_zx279133
    select PACKAGE_kmod-zte-zx279201-uapi
    select PACKAGE_ip-full

  config FTTR_PLATFORM_ZTE_ZX279201_ZWRT
    bool "ZTE ZX279201 ZWRT native peripheral userspace backend"
    depends on TARGET_zte_zx279133
    select PACKAGE_ip-full
    help
      Select the ZWRT `/dev/peripheral` userspace backend with laser lease,
      mini-olt baseline OMCI transport and aggregate fttr0 datapath control.
      Compile-time dual-backend builds still fail closed at runtime selection.
      Do not select together with the own mini-OLT backend.

  endchoice
  config FTTR_DEVICE_HL202
    bool "Compile HL202-DU-C adapter (verified business and MQTT commands)"
    depends on PACKAGE_openwrt-fttr
    default y
  config FTTR_DEVICE_HWTC
    bool "Compile HWTC adapters (standard OMCI and model profiles)"
    depends on PACKAGE_openwrt-fttr
    default y
  config FTTR_DEVICE_STAR
    bool "Compile STAR adapter (SG631Z-C identity, generic OMCI bridge)"
    depends on PACKAGE_openwrt-fttr
    default y
  config FTTR_DEVICE_ZTE
    bool "Compile ZTE adapter (ZXHN G1612 identity, generic OMCI bridge)"
    depends on PACKAGE_openwrt-fttr
    default y
  config FTTR_DEVICE_SCTY
    bool "Compile SCTY TY-FS803G adapter (OMCI bridge only; CWMP unverified)"
    depends on PACKAGE_openwrt-fttr
    default y
  config FTTR_ACS
    bool "Compile embedded minimal CWMP ACS (runtime UCI switch)"
    depends on PACKAGE_openwrt-fttr
    default y
  config FTTR_ACS_BRIDGE
    bool "Compile selective FTTR ONU ACS hijack and redirect (runtime UCI switch)"
    depends on PACKAGE_openwrt-fttr && FTTR_ACS
    default y
    help
      Selectively redirect plain-HTTP CWMP traffic from FTTR ONUs aimed at
      configured target IPv4 addresses or CIDRs to the local embedded ACS.
  config FTTR_DEVICE_FIBERHOME
    bool "Compile experimental FiberHome HG6371F-C / HG6371F bridge (explicit opt-in)"
    depends on PACKAGE_openwrt-fttr
    default y
  config FTTR_DEVICE_BCM68252
    bool "Compile manually selectable Broadcom BCM68252 discovered bridge"
    depends on PACKAGE_openwrt-fttr
    default y
  config FTTR_DEVICE_REALTEK
    bool "Compile experimental Realtek TYFCA1 OMCI bridge adapter"
    depends on PACKAGE_openwrt-fttr
    default y
  config FTTR_DEVICE_UMZQ
    bool "Compile UMZQ UNP720Z adapter (generic OMCI bridge with unlocked ME 340 start state)"
    depends on PACKAGE_openwrt-fttr
    default y
  config FTTR_DEVICE_CMIOT
    bool "Compile CMIOT P2Ng-CIN CWMP identity and candidate contract"
    depends on PACKAGE_openwrt-fttr
    default y
  config FTTR_MQTT
    bool "Compile controller-owned MQTT broker and clients"
    depends on PACKAGE_openwrt-fttr
    default y
  config FTTR_MQTT_BRIDGE
    bool "Compile selective bridge-mode MQTT redirect (runtime UCI switch)"
    depends on PACKAGE_openwrt-fttr && FTTR_MQTT
    default y
    help
      Passively observe bridge-port DHCP/1883 SYN evidence and selectively
      redirect verified HL202 sub-gateways to the local MQTT broker in
      upstream-DHCP bridge mode.
  config FTTR_SMARTLINK
    bool "Compile SmartLink v2 provisioning subsystem for HWTC"
    depends on PACKAGE_openwrt-fttr && FTTR_DEVICE_HWTC
    default y
    help
      Compile the independent SmartLink v2 server. Runtime listening remains
      inactive until SmartLink credentials and adapter selection are enabled.
  config FTTR_MIMALLOC
    bool "Use mimalloc for fttrd Rust allocations"
    depends on PACKAGE_openwrt-fttr
    default n
    help
      Select mimalloc 3.5.3 for the daemon only, without explicit THP advice.
      The service uses on-demand commit and a bounded-delay low-retention policy.
      Enabling this also sets RUST_PREFER_DYNAMIC:=0 on main-tree Rust layouts
      so daemon allocations are not mixed with a shared libstd allocator shim.
      Compare target RSS, CPU and long-running service behavior when tuning.
  config FTTR_NPU
    bool "Compile fttrd NPU offload coordination (runtime UCI switch)"
    depends on PACKAGE_openwrt-fttr && (FTTR_PLATFORM_H3C_HM2004_DU || FTTR_PLATFORM_FIBERHOME_AN4475_G2)
    default y
    help
      Coordinate driver admission and existing fw4 hooks inside fttrd.
      Disable to build without the NPU control service; software bridging remains available.
endef

RUST_PKG_FEATURES:=$(if $(CONFIG_FTTR_PLATFORM_H3C_HM2004_DU),platform-h3c-hm2004-du) $(if $(CONFIG_FTTR_PLATFORM_FIBERHOME_AN4475_G2),platform-fiberhome-an4475-g2) $(if $(CONFIG_FTTR_PLATFORM_TIANYI_TYFZA1),platform-tianyi-tyfza1) $(if $(CONFIG_FTTR_PLATFORM_ZTE_ZX279201),platform-zte-zx279201) $(if $(CONFIG_FTTR_PLATFORM_ZTE_ZX279201_ZWRT),platform-zte-zx279201-zwrt) $(if $(CONFIG_FTTR_DEVICE_HL202),device-hl202) $(if $(CONFIG_FTTR_DEVICE_HWTC),device-hwtc) $(if $(CONFIG_FTTR_DEVICE_STAR),device-star) $(if $(CONFIG_FTTR_DEVICE_ZTE),device-zte) $(if $(CONFIG_FTTR_DEVICE_SCTY),device-scty) $(if $(CONFIG_FTTR_DEVICE_FIBERHOME),device-fiberhome) $(if $(CONFIG_FTTR_DEVICE_REALTEK),device-realtek) $(if $(CONFIG_FTTR_DEVICE_UMZQ),device-umzq) $(if $(CONFIG_FTTR_DEVICE_CMIOT),device-cmiot) $(if $(CONFIG_FTTR_ACS),acs) $(if $(and $(CONFIG_FTTR_ACS),$(CONFIG_FTTR_ACS_BRIDGE)),acs-bridge) $(if $(CONFIG_FTTR_MQTT),mqtt) $(if $(and $(CONFIG_FTTR_MQTT),$(CONFIG_FTTR_MQTT_BRIDGE)),mqtt-bridge) $(if $(and $(CONFIG_FTTR_NPU),$(or $(CONFIG_FTTR_PLATFORM_H3C_HM2004_DU),$(CONFIG_FTTR_PLATFORM_FIBERHOME_AN4475_G2))),npu)
RUST_PKG_FEATURES+=$(if $(and $(CONFIG_FTTR_DEVICE_HWTC),$(CONFIG_FTTR_SMARTLINK)),smartlink)
RUST_PKG_FEATURES+=$(if $(CONFIG_FTTR_DEVICE_BCM68252),device-bcm68252)
# Build the daemon and standalone CLI separately to avoid Cargo feature unification.
# allocator-mimalloc is daemon-only and excluded from fttrctl.
CARGO_PKG_ARGS+= --no-default-features --frozen

define Build/Compile
	$(call Build/Compile/Cargo,,--bin fttrd $(if $(CONFIG_FTTR_MIMALLOC),--features allocator-mimalloc))
	$(call Build/Compile/Cargo,crates/fttrctl,--bin fttrctl)
endef

define Build/Prepare
	mkdir -p $(PKG_BUILD_DIR)
	$(CP) ./src/Cargo.toml ./src/Cargo.lock $(PKG_BUILD_DIR)/
	$(CP) ./src/src $(PKG_BUILD_DIR)/
	[ -d ./src/crates ] && $(CP) ./src/crates $(PKG_BUILD_DIR)/ || true
	[ -d ./src/tools ] && $(CP) ./src/tools $(PKG_BUILD_DIR)/ || true
endef

# Populate the shared $(CARGO_HOME) registry and Git caches before compilation.
# Fetch every platform in Cargo.lock: cargo install --frozen can require sources
# excluded by fetch --target (e.g. encoding_rs -> core_detect on aarch64).
# --frozen above keeps the compile phase offline and enforces Cargo.lock.
define Build/Configure
	$(CARGO_PKG_VARS) $(or $(CARGO),cargo) fetch --locked \
		--manifest-path $(PKG_BUILD_DIR)/Cargo.toml
endef

define Package/openwrt-fttr/install
	$(INSTALL_DIR) $(1)/usr/sbin
	$(INSTALL_BIN) $(PKG_INSTALL_DIR)/bin/fttrctl $(1)/usr/sbin/
	$(INSTALL_BIN) $(PKG_INSTALL_DIR)/bin/fttrd $(1)/usr/sbin/
	$(INSTALL_DIR) $(1)/etc/init.d
	$(INSTALL_BIN) ./files/fttr.init $(1)/etc/init.d/fttr
	$(INSTALL_DIR) $(1)/etc/config
	$(INSTALL_CONF) ./files/fttr.config $(1)/etc/config/fttr
	$(INSTALL_DIR) $(1)/lib/upgrade/keep.d
	$(INSTALL_DATA) ./files/fttr.keep $(1)/lib/upgrade/keep.d/fttr
endef

define Package/openwrt-fttr/conffiles
/etc/config/fttr
endef

$(eval $(call RustBinPackage,openwrt-fttr))
$(eval $(call BuildPackage,openwrt-fttr))
