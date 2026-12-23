#!/bin/sh
# Install sysxinit into this Debian system as an *alternative* init.
# This does not change GRUB_DEFAULT: use `grub-reboot sysxinit` for a one-shot
# boot, or set GRUB_DEFAULT=sysxinit explicitly.
set -e

SRC=$(dirname "$(readlink -f "$0")")

echo "== 安装二进制到 /usr/local =="
install -d /usr/local/sbin /usr/local/bin
install -m 0755 "$SRC/bin/sysxinit"  /usr/local/sbin/sysxinit
install -m 0755 "$SRC/bin/initctl"      /usr/local/bin/initctl
install -m 0755 "$SRC/bin/sysxinit-shutdown" /usr/local/bin/sysxinit-shutdown

echo "== 安装服务脚本到 /etc/rc.d =="
if [ -d /etc/rc.d ] && [ -n "$(ls -A /etc/rc.d 2>/dev/null)" ]; then
    backup=/etc/rc.d.bak.$(date +%s)
    cp -a /etc/rc.d "$backup"
    echo "   已有 /etc/rc.d，备份到 $backup"
fi
install -d /etc/rc.d
for f in "$SRC"/rc.d/*; do
    install -m 0755 "$f" "/etc/rc.d/$(basename "$f")"
done

echo "== 安装 GRUB 条目（不修改默认启动项）=="
install -m 0755 "$SRC/grub.d/45_sysxinit" /etc/grub.d/45_sysxinit
cp -a /boot/grub/grub.cfg "/boot/grub/grub.cfg.bak.$(date +%s)" 2>/dev/null || true
update-grub >/dev/null 2>&1 || grub-mkconfig -o /boot/grub/grub.cfg >/dev/null 2>&1
grep -q "sysxinit" /boot/grub/grub.cfg && echo "   GRUB 条目已生成"

echo "== 校验 =="
/usr/local/sbin/sysxinit --version
/usr/local/sbin/sysxinit --dry-run --services-dir /etc/rc.d | head -20

echo "== 完成。默认启动项未改动；临时启动用 grub-reboot sysxinit。=="
