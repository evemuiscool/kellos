#!/usr/bin/env bash
# Cargo runner: `bootimage runner`, plus per-test QEMU tweaks.
# Tests named pcie_q35* run on the q35 machine (PCIe + MCFG/ECAM) with a PCIe root
# port, instead of the default i440fx. The default stays i440fx because on q35
# `-drive if=ide` attaches to AHCI, which our ATA PIO driver can't see.
exe="$1"; shift
case "$(basename "$exe")" in
  pcie_q35*) exec bootimage runner "$exe" "$@" -machine q35 -device pcie-root-port,id=rp0,chassis=1,bus=pcie.0 ;;
  *) exec bootimage runner "$exe" "$@" ;;
esac
