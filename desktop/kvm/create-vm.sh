#!/bin/bash
# Build the agent desktop as a KVM VM (libvirt): Ubuntu 24.04 cloud image + cloud-init running
# guest-setup.sh. Keys are generated here for this install, never shipped in the repository.
#
#   create-vm.sh [--name hermes-desktop] [--ram 6144] [--cpus 4] [--disk 24]
# Writes the host-side SSH key and pinned known_hosts to $DUET_STATE_DIR/vm_access and prints
# the DUET_SSH_TARGET to put in the .env.
set -euo pipefail
NAME=hermes-desktop RAM=6144 CPUS=4 DISK=24
while [ $# -gt 0 ]; do
  case $1 in
    --name) NAME=$2; shift 2 ;; --ram) RAM=$2; shift 2 ;;
    --cpus) CPUS=$2; shift 2 ;; --disk) DISK=$2; shift 2 ;;
    *) echo "unknown option $1" >&2; exit 2 ;;
  esac
done
HERE=$(cd "$(dirname "$0")" && pwd)
STATE=${DUET_STATE_DIR:-$HOME/.local/share/inkling-duet}
ACCESS=$STATE/vm_access
IMAGES=${DUET_VM_IMAGES:-/var/lib/libvirt/images/inkling-duet}
IMG_URL=https://cloud-images.ubuntu.com/noble/current
IMG=noble-server-cloudimg-amd64.img
VIRSH="virsh -c qemu:///system"

for cmd in virsh virt-install cloud-localds qemu-img ssh-keygen curl; do
  command -v $cmd >/dev/null || { echo "missing $cmd (install.sh --backend kvm installs it)" >&2; exit 1; }
done
[ -e /dev/kvm ] || { echo "/dev/kvm is missing: enable virtualization (or nested virtualization) first" >&2; exit 1; }
if $VIRSH dominfo "$NAME" >/dev/null 2>&1; then
  echo "VM $NAME already exists; remove it with: virsh -c qemu:///system undefine --nvram --remove-all-storage $NAME" >&2
  exit 1
fi

work=$(mktemp -d); trap 'rm -rf "$work"' EXIT
install -d -m 700 "$ACCESS"
[ -f "$ACCESS/guest_access" ] || ssh-keygen -q -t ed25519 -N '' -C "inkling-duet host" -f "$ACCESS/guest_access"
ssh-keygen -q -t ed25519 -N '' -C "$NAME host key" -f "$work/hostkey"

echo "Downloading and checking the Ubuntu 24.04 cloud image…"
sudo install -d -m 750 "$IMAGES"
cache=$STATE/cache; mkdir -p "$cache"
curl -fsSL -o "$cache/SHA256SUMS" "$IMG_URL/SHA256SUMS"
if ! (cd "$cache" && grep " \*$IMG\$" SHA256SUMS | sha256sum -c --status - 2>/dev/null); then
  curl -fL --progress-bar -o "$cache/$IMG" "$IMG_URL/$IMG"
  (cd "$cache" && grep " \*$IMG\$" SHA256SUMS | sha256sum -c -)
fi
sudo qemu-img convert -O qcow2 "$cache/$IMG" "$IMAGES/$NAME.qcow2"
sudo qemu-img resize -q "$IMAGES/$NAME.qcow2" "${DISK}G"

setup_b64=$(base64 -w0 "$HERE/../guest-setup.sh")
cat > "$work/user-data" <<EOF
#cloud-config
hostname: $NAME
manage_etc_hosts: true
ssh_pwauth: false
disable_root: true
users:
  - name: hermes
    gecos: Agent Desktop
    shell: /bin/bash
    groups: [sudo, audio, video]
    sudo: "ALL=(ALL) NOPASSWD:ALL"
    lock_passwd: true
    ssh_authorized_keys:
      - $(cat "$ACCESS/guest_access.pub")
ssh_deletekeys: true
ssh_keys:
  ed25519_private: |
$(sed 's/^/    /' "$work/hostkey")
  ed25519_public: $(cat "$work/hostkey.pub")
package_update: true
packages: [qemu-guest-agent]
write_files:
  - path: /root/guest-setup.sh
    permissions: "0700"
    encoding: b64
    content: $setup_b64
runcmd:
  - [bash, /root/guest-setup.sh, install]
  - [bash, /root/guest-setup.sh, services]
final_message: "Inkling Dots desktop ready after \$UPTIME seconds"
EOF
printf 'instance-id: %s\nlocal-hostname: %s\n' "$NAME-$(date +%s)" "$NAME" > "$work/meta-data"
cloud-localds "$work/seed.iso" "$work/user-data" "$work/meta-data"
sudo install -m 640 "$work/seed.iso" "$IMAGES/$NAME-seed.iso"

sudo virt-install --connect qemu:///system --name "$NAME" --memory "$RAM" --vcpus "$CPUS" \
  --cpu host-passthrough --os-variant ubuntu24.04 --import \
  --disk "path=$IMAGES/$NAME.qcow2,format=qcow2,bus=virtio" \
  --disk "path=$IMAGES/$NAME-seed.iso,device=cdrom" \
  --network network=default,model=virtio --graphics none --noautoconsole \
  --channel unix,target.type=virtio,target.name=org.qemu.guest_agent.0
$VIRSH autostart "$NAME" >/dev/null

echo "Waiting for the VM's address…"
ip=''
for _ in $(seq 1 120); do
  ip=$($VIRSH domifaddr "$NAME" 2>/dev/null | awk '/ipv4/ {print $4}' | cut -d/ -f1 | head -1)
  [ -n "$ip" ] && break; sleep 2
done
[ -n "$ip" ] || { echo "The VM did not get an address; check: virsh -c qemu:///system console $NAME" >&2; exit 1; }
echo "$ip $(cut -d' ' -f1-2 "$work/hostkey.pub")" > "$ACCESS/known_hosts"
chmod 600 "$ACCESS/known_hosts"

echo "Waiting for cloud-init to finish installing the desktop (5–15 minutes)…"
ssh_opts=(-F /dev/null -i "$ACCESS/guest_access" -o BatchMode=yes -o IdentitiesOnly=yes -o StrictHostKeyChecking=yes
          -o UserKnownHostsFile="$ACCESS/known_hosts" -o ConnectTimeout=5)
for _ in $(seq 1 180); do
  ssh "${ssh_opts[@]}" "hermes@$ip" test -f /var/lib/agent-desktop-ready 2>/dev/null && break
  sleep 5
done
ssh "${ssh_opts[@]}" "hermes@$ip" test -S /home/hermes/.agent-desktop/rfb.sock \
  || { echo "Desktop not ready yet; follow progress with: ssh ${ssh_opts[*]} hermes@$ip sudo tail -f /var/log/cloud-init-output.log" >&2; exit 1; }
echo "DUET_SSH_TARGET=hermes@$ip"
