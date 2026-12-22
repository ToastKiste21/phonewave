# Xiaomi Redmi Note 11S 5G (opal)

**Early, for developers with a way back.** On this kernel the phone does
not charge, makes no calls, not even emergency calls, and has no touch,
mobile data, Wi-Fi, Bluetooth or suspend. Installing replaces everything
on `userdata`, and a mistake while flashing can leave the phone unable to
start until you restore it from a computer. FEATURES.md says what works.

MediaTek Dimensity 810 (MT6833), Mali-G57 MC2, UFS, 1080x2400 60/90 Hz LCD
(Novatek NT36672C on MIPI C-PHY). The phone runs Arch Linux on
linux-perpetua from the shared image (`image/`) on `userdata`. `opal` is
A/B and has no `init_boot` partition, so `boot_<slot>` (128 MiB) holds the
gzip-compressed kernel, the shared early userspace ramdisk, the stock DTB
table, and after them the erofs tail (modules, unit links, and hardware
configuration).

Only `opal` is supported: its bootloader answers `fastboot getvar product`
with `opal`. Other phones on the MT6833 are different hardware; never
flash this phone's images on one of them.

## Boot image

The kernel replaces the bootloader's device tree with its own (FDT handoff).
Android boot header v2 (128 MiB `boot_<slot>` partition, 4096-byte pages,
stock DTB table preserved for LK). `boot/build-boot.sh` takes the ramdisk
of the `init_boot` image `image/build` wrote and packs it with
linux-perpetua's `devices/boot/android-v2` (without `--dtb`) and `--tail`.

`boot` is chained in `vbmeta`: LK reads the boot image's AVB metadata
through the footer at the very end of the partition, so the image always
fills the whole 128 MiB. A shorter image, or one without the footer, makes
LK restart in a loop and show nothing. For a gzip kernel `android-v2` writes
an unsigned footer (algorithm `NONE`); whether this phone's LK, unlocked,
starts such an image has not been tried yet.

Vendor firmware is not packed into `boot.img`: in early userspace the
shared `image/stock-firmware`, as `boot/tail/stock-firmware.conf` says,
reads the Android LP metadata of `super`, maps the booted slot's `vendor`
read-only and mounts it at `/run/stock-firmware/vendor`, where the Beanpod
TEE's trusted apps are, and binds the touch firmware into
`/usr/lib/modules/<release>/firmware/`. Xiaomi's fastboot package fills
only `vendor_a` and leaves `vendor_b` empty until an update writes it, so
Linux goes on the slot Android last ran from: that slot's `vendor` holds
the firmware.

Private inputs live in the vault,
`${PHONEWAVE_VAULT:-/mnt/development/denial-os/device-vault}/opal`:
`stock/boot.img` with `stock/SHA256SUMS`, the template of the v2 header,
the stock DTB table and the AVB parameters; and `boot/`, the built images.
The template is `images/boot.img` (SHA-256
`d0d9eae55cff8819374c60f575a750be8568876df6d8767a125fd3b1e2ab4b04`) of
Xiaomi's fastboot package of the tested release, `V816.0.4.0.TGLEUXM`
(`opal_eea_global_images_OS1.0.4.0.TGLEUXM_20240913.0000.00_13.0_eea_3e901f8840.tgz`),
which writes it to both slots; `build-boot.sh` refuses any other file. A
`boot` partition read back from a phone is no template: it holds whatever
was flashed there last.

Packaging a kernel release N: run
`boot/build-boot.sh N INIT_BOOT [--name NAME]`. It builds `devices-N-opal`
through linux-perpetua-build unless it exists and writes
`boot/boot-NAME.img` in the vault. Needs zsh, python3, unpack_bootimg,
mkbootimg, avbtool and mkfs.erofs (erofs-utils).

## What you need

- A computer with `fastboot` and a USB cable.
- An unlocked bootloader. Xiaomi unlocks it with its own tool, after a
  waiting time it sets for your Mi account; unlocking wipes the phone.
- The tested stock firmware, `V816.0.4.0.TGLEUXM` (HyperOS
  OS1.0.4.0.TGLEUXM, the EEA release), on the slot Android runs from.
  The phone shows it under About phone. Another release may work, with
  other hashes in `boot/tail/stock-firmware.sha256`; the phone then says
  at boot that its firmware is not the tested one.
- Xiaomi's fastboot package of that release: its `images/boot.img` is the
  template above and, with its `flash_all.sh`, the way back to Android.
- The parts of the install: a linux-perpetua kernel release with
  `devices/opal` (`../README.md`, "A kernel release"), the shared
  `userdata.img` and `init_boot.img` that `image/build` writes
  (`image/README.md`), and from them `boot-NAME.img` (above), all from
  current linux-perpetua `perpetua/v7.3` and Phonewave `main`.
- A battery charged to at least half: this kernel does not charge it yet.

Xiaomi phones refuse firmware below their anti-rollback level. Never flash
a release older than the one the phone runs, and never run
`flash_all_lock.sh`: it locks the bootloader again, and a locked bootloader
starts nothing but Xiaomi's signed images.

## Partitions

`opal` is A/B. Linux stays on the slot Android last ran from
(`fastboot getvar current-slot`).

- Write only `boot_<slot>` of that slot, from the bootloader's fastboot.
  Its rollback is Xiaomi's `images/boot.img`.
- Never write `lk*`, `preloader*`, `vbmeta*`, `dtbo*`, `super`, `md1img*`,
  `nvram`, `nvdata`, `nvcfg`, `protect1`, `protect2`, `persist`,
  `proinfo`, `seccfg` or `misc`, and never switch the active slot.
- LK keeps the A/B state in `misc` (`bootloader_control`) and starts the
  slot named there; the tail's `phone.conf` says so (`boot-slots=misc`), and
  slot-success writes nothing on this phone. Whether LK also changes that
  state by itself is not settled: an earlier measurement, with another
  Linux setup on this phone, found the slots' priorities swapped after a
  start; later measurements found the state unchanged after each start.
  Why they differ is not known. Should LK swap them, the start after
  Linux's goes to the other slot (Recovery). Do not count on the other slot
  after a failed start either.
- `userdata` holds the Denial root filesystem once installed. Writing it
  replaces Android's user data.
- Never use `fastboot boot`: it crashes LK. Never add to the kernel command
  line (`android-v2 --append-cmdline`): LK passes at most 2048 bytes and
  adds many words of its own.

## Back up first

`nvram`, `nvdata`, `nvcfg`, `protect1`, `protect2`, `persist` and `proinfo`
hold the phone's IMEI and radio calibration. They exist only on this phone,
and nothing can make them again. Nothing here writes them, but copy them
off the phone before you install, read each one twice, and keep a copy only
if both reads have the same SHA-256. Keep them private: never share them,
and never flash another phone's copies.

The install screen can do it (step 3 below). Its USB serial shell is root:
on the computer, open it with a serial terminal (`picocom /dev/ttyACM0`)
and add your SSH public key:

    mkdir -p /root/.ssh && cat >> /root/.ssh/authorized_keys

Paste the key, then Ctrl-D. Give the computer's end of the USB network
`10.77.71.1/30` (the install screen hands out no address), then, on the
computer:

```sh
for p in nvram nvdata nvcfg protect1 protect2 persist proinfo; do
	for read in 1 2; do
		ssh root@10.77.71.2 "dev=\$(grep -lx PARTNAME=$p /sys/class/block/*/uevent); dd if=/dev/\$(basename \${dev%/uevent}) bs=1M" > $p.$read.img
	done
	cmp $p.1.img $p.2.img && sha256sum $p.1.img
done
```

## Installing

1. Switch the phone off, connect it to the computer, then hold
   **Power + Volume Down** for LK's fastboot, and check the phone and its
   slot:

   ```sh
   fastboot getvar product        # opal
   fastboot getvar current-slot   # a or b: SLOT below
   ```

2. Write the boot image to that slot and start it:

   ```sh
   fastboot flash boot_SLOT boot-NAME.img
   fastboot reboot
   ```

   With no Denial root on `userdata` the phone stops at the install screen.

3. Back up the partitions above.

4. Write the root and an SSH key from the install screen's fastboot:

   ```sh
   fastboot flash userdata userdata.img
   fastboot flash ssh-key id_ed25519.pub   # your SSH public key
   fastboot reboot
   ```

   The install screen's fastboot runs over the kernel's MUSB gadget, which
   stalled in long writes on an earlier kernel for this phone: the computer
   had sent everything and the phone still waited. If that happens, hold
   Power until the phone is off, start LK's fastboot as in step 1 and write
   the root from there, as Xiaomi's own `flash_all.sh` writes `userdata`:
   `fastboot flash userdata userdata.img`, then `fastboot reboot`. LK's
   fastboot has no `ssh-key`, and with a root on `userdata` the phone starts
   that root, not the install screen. The key can follow from the install
   screen once linux-perpetua reads this phone's volume keys (Recovery).

Until linux-perpetua drives the touchscreen on this phone, setup cannot be
finished on the screen. A flashed SSH key waits in the root for the account
setup makes (`image/README.md`), so until then the installed system lets
nobody in over SSH either.

This install, and the backup above, have not been tried on this phone with
a linux-perpetua kernel yet.

## Recovery

- LK's fastboot (**Power + Volume Down** from power-off) works whatever
  Linux does. Flashing Xiaomi's `images/boot.img` to the same slot starts
  Android's kernel again: `fastboot flash boot_SLOT images/boot.img`.
- Should the phone start the other slot, make Linux's slot active again
  from LK's fastboot: `fastboot set_active SLOT`, then `fastboot reboot`.
- Back to Android: from LK's fastboot, run the `flash_all.sh` of Xiaomi's
  fastboot package of the release the phone runs (never
  `flash_all_lock.sh`). It checks the anti-rollback level and the product;
  writes the bootloaders, `boot`, `dtbo`, `vbmeta` and the other firmware
  images to both slots, but the modem's `md1img` only to slot `a`; writes
  `super`, a few other single partitions and the package's `userdata`,
  which replaces yours; and makes slot `a` active. It leaves `nvram`,
  `nvdata`, `persist` and the other calibration partitions alone. Android
  then starts as on a new phone.
- Hold a volume key while the phone starts to stop at the install screen
  (fastboot, USB serial shell and SSH at `10.77.71.2`), once
  linux-perpetua reads this phone's keys.
- The last resort is MediaTek's boot ROM mode (Volume Up + Volume Down
  while the cable goes in) with your own backup. Used wrongly it can leave
  the phone dead; never write another phone's partitions with it.

## Modem

linux-perpetua does not start the MT6833 modem yet. There are no calls,
not even emergency calls, no SMS and no mobile data.

## Denial

linux-perpetua has no display or GPU driver for this phone yet: there is
only the framebuffer the bootloader leaves lit, and no render node.

## Reporting problems

Say which kernel release and boot image you ran, and attach the boot log
(`journalctl -b` and `dmesg`). Read them before you share them: the kernel
command line in them carries the phone's serial number
(`androidboot.serialno`) and other IDs of this one phone, and logs can hold
the IMEI, IMSI, ICCID, phone number, Wi-Fi and Bluetooth addresses, cell
IDs and network names. Remove all of them. Never attach images of `nvram`,
`nvdata`, `nvcfg`, `protect1`, `protect2`, `persist` or `proinfo`, modem
crash dumps, or the device tree the bootloader passes.
