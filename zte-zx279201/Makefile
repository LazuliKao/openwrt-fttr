include $(TOPDIR)/rules.mk
include $(INCLUDE_DIR)/kernel.mk

PKG_NAME:=zte-zx279201
PKG_RELEASE:=2
PKG_LICENSE:=GPL-2.0-only
PKG_URL:=https://github.com/LazuliKao/openwrt-fttr/tree/main/zte-zx279201
PKG_BUILD_DIR:=$(KERNEL_BUILD_DIR)/$(PKG_NAME)

include $(INCLUDE_DIR)/package.mk

define KernelPackage/zte-zx279201-uapi
  SUBMENU:=Other modules
  TITLE:=ZTE ZX279201 mini-OLT companion transport and fttr0 netdev
  DEPENDS:=@TARGET_zx279133
  CONFLICTS:=kmod-zte-zx279201
  FILES:=$(PKG_BUILD_DIR)/zte-zx279201.ko
  AUTOLOAD:=$(call AutoProbe,zte-zx279201)
endef

define KernelPackage/zte-zx279201-uapi/description
  Out-of-tree driver for the ZTE ZX279201 mini-OLT companion chip used on
  supported ZTE ZX279201 boards. Exposes /dev/zx279201 for locked 25-bit register access and
  event-driven private-TPID (0x0701 OMCI / 0x0702 data) framing, plus the
  fttr0 802.1Q trunk netdev attached to immortalwrt-wen zx279132_eth hooks.
endef

define Build/Prepare
	$(CP) ./src/Kbuild ./src/zx279201.c ./src/zx279201-uapi.h $(PKG_BUILD_DIR)/
endef

define Build/Compile
	$(KERNEL_MAKE) M="$(PKG_BUILD_DIR)" modules
endef

$(eval $(call KernelPackage,zte-zx279201-uapi))
