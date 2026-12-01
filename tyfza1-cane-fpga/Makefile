include $(TOPDIR)/rules.mk
include $(INCLUDE_DIR)/kernel.mk

PKG_NAME:=tyfza1-cane-fpga
PKG_RELEASE:=1
PKG_LICENSE:=GPL-2.0-only
PKG_URL:=https://github.com/LazuliKao/openwrt-fttr/tree/main/tyfza1-cane-fpga
PKG_BUILD_DIR:=$(KERNEL_BUILD_DIR)/$(PKG_NAME)

include $(INCLUDE_DIR)/package.mk

define KernelPackage/tyfza1-cane-fpga
  SUBMENU:=Other modules
  TITLE:=Tianyi TYFZA1 Cane 2.5G FTTR FPGA MDIO/SPI transport
  DEPENDS:=@TARGET_rtl9617c
  FILES:=$(PKG_BUILD_DIR)/tyfza1-cane-fpga.ko
  AUTOLOAD:=$(call AutoProbe,tyfza1-cane-fpga)
endef

define KernelPackage/tyfza1-cane-fpga/description
  Thin MDIO Clause-22 register transport, GPIO reset/status control, NVMEM
  calibration readback, and DW-SPI0 bitstream streaming for the Tianyi TYFZA1
  Cane 2.5G FTTR FPGA (/dev/fpga_mdio). All GPON/SerDes/optical policy lives
  in openwrt-fttr userspace. Requires a realtek,cane-fttr-fpga DTS node.
endef

define Build/Prepare
	$(CP) ./src/Makefile ./src/cane-fpga.c ./src/cane-fpga-uapi.h $(PKG_BUILD_DIR)/
endef

define Build/Compile
	$(KERNEL_MAKE) M="$(PKG_BUILD_DIR)" modules
endef

$(eval $(call KernelPackage,tyfza1-cane-fpga))
