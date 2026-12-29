include $(TOPDIR)/rules.mk

PKG_NAME:=fttr-omci-agent
PKG_VERSION:=0.2
PKG_RELEASE:=14
PKG_LICENSE:=Apache-2.0
PKG_CONFIG_DEPENDS:=CONFIG_FTTR_OMCI_AGENT_DEFAULT_READ_WRITE

DL_SUBDIR:=$(PKG_NAME)-$(PKG_VERSION)

include $(INCLUDE_DIR)/package.mk

# Zig is not part of the OpenWrt toolchain, so the pinned host release is
# fetched into $(DL_DIR) and unpacked inside the package build directory.
ZIG_VERSION:=0.17.1
ZIG_DIST:=zig-x86_64-linux-$(ZIG_VERSION)
ZIG:=$(PKG_BUILD_DIR)/$(ZIG_DIST)/zig

define Package/fttr-omci-agent
  SECTION:=utils
  CATEGORY:=Utilities
  SUBMENU:=Airoha
  TITLE:=FTTR OMCI mailbox agent
  DEPENDS:=@TARGET_airoha_en7523 +libuci +ubus
endef

define Package/fttr-omci-agent/config
  config FTTR_OMCI_AGENT_DEFAULT_READ_WRITE
    bool "Default agent to enabled read/write management"
    default y
    help
      Install a default fttr_omci configuration with enabled=1 and managed=1,
      and treat missing enabled/managed options as enabled. Disable to require
      an explicit fttr_omci configuration for startup and writes.
endef

define Package/fttr-omci-agent/description
  FTTR OMCI mailbox agent with UCI inventory and staged configuration apply.
endef

define Build/Prepare
	mkdir -p $(PKG_BUILD_DIR)
	$(CP) ./src $(PKG_BUILD_DIR)/
	printf '%s\n' \
		'// SPDX-License-Identifier: Apache-2.0' \
		'pub const enabled: bool = $(if $(CONFIG_FTTR_OMCI_AGENT_DEFAULT_READ_WRITE),true,false);' \
		'pub const managed: bool = $(if $(CONFIG_FTTR_OMCI_AGENT_DEFAULT_READ_WRITE),true,false);' \
		> $(PKG_BUILD_DIR)/src/defaults.zig
endef

# Pass FTTR_OMCI_AGENT_BINARY=/abs/path/to/fttr-omci-agent to package an
# executable that was cross-compiled elsewhere.
ifeq ($(strip $(FTTR_OMCI_AGENT_BINARY)),)

# Zig triples are not the GCC ones: OpenWrt spells arm/musl as muslgnueabi and
# writes CPU names with underscores (cortex-a7 -> cortex_a7).
ZIG_TARGET:=$(OPTIMIZE_FOR_CPU)-linux-$(subst muslgnueabi,musleabi,$(TARGET_SUFFIX))
ZIG_CPU:=$(if $(CPU_TYPE),$(subst -,_,$(CPU_TYPE)),baseline)

define Download/zig
  URL:=https://ziglang.org/download/$(ZIG_VERSION)/
  FILE:=$(ZIG_DIST).tar.xz
  HASH:=3581863e3cbcfd0fce0efc682ce7e9e93da96668a977791d356a26d2a7e9b17a
endef
$(eval $(call Download,zig))

define Build/Compile
	@[ -x "$(ZIG)" ] || $(TAR) -xf "$(DL_DIR)/$(ZIG_DIST).tar.xz" -C $(PKG_BUILD_DIR)
	cd $(PKG_BUILD_DIR) && $(ZIG) build-exe src/main.zig \
		-target $(ZIG_TARGET) \
		-mcpu $(ZIG_CPU) \
		-O ReleaseSmall \
		-lc -dynamic \
		-femit-bin=$(PKG_NAME)
endef

else

define Build/Compile
	@test -f "$(FTTR_OMCI_AGENT_BINARY)" || { \
		echo "FTTR_OMCI_AGENT_BINARY=$(FTTR_OMCI_AGENT_BINARY) not found" >&2; exit 1; }
	$(CP) "$(FTTR_OMCI_AGENT_BINARY)" $(PKG_BUILD_DIR)/$(PKG_NAME)
endef

endif

define Package/fttr-omci-agent/install
	$(INSTALL_DIR) $(1)/usr/sbin $(1)/etc/init.d
	$(INSTALL_BIN) $(PKG_BUILD_DIR)/$(PKG_NAME) $(1)/usr/sbin/
	$(INSTALL_BIN) ./files/fttr-omci-agent.init $(1)/etc/init.d/$(PKG_NAME)
	$(SED) 's/@FTTR_OMCI_DEFAULT_ENABLED@/$(if $(CONFIG_FTTR_OMCI_AGENT_DEFAULT_READ_WRITE),1,0)/g' $(1)/etc/init.d/$(PKG_NAME)
	[ -z "$(CONFIG_FTTR_OMCI_AGENT_DEFAULT_READ_WRITE)" ] || { \
		$(INSTALL_DIR) $(1)/etc/uci-defaults; \
		$(INSTALL_BIN) ./files/90-fttr_omci $(1)/etc/uci-defaults/90-fttr_omci; \
	}
endef

$(eval $(call BuildPackage,fttr-omci-agent))
