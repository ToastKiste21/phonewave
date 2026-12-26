# braun

Camera service for Qualcomm phones. It finds the cameras the kernel offers,
routes one through qcom-camss to memory as packed 10-bit raw, and does
everything after that itself, without libcamera: auto exposure, white
balance, focus, the preview, and the bracketed burst a photo is developed
from. Apps get previews and photos; the Camera app is one.

## What the phone needs

- A `qcom-camss` media graph, with each sensor's driver linked to a CSIPHY.
  braun routes CSIPHY → `msm_csid0` → `msm_vfe0_rdi0` → `msm_vfe0_video0`.
- Sensor drivers with 10-bit Bayer output and the standard controls:
  `exposure`, `analogue_gain`, `horizontal_blanking`, `pixel_rate`,
  `camera_orientation` and `camera_sensor_rotation`. A focus motor is a
  lens entity on an ancillary link from its sensor, with
  `focus_absolute`.
- The `braun` user, which the package makes, in the `video` group.

## Cameras and their files

braun takes from the kernel what it says: the frame size and Bayer order,
the line time and exposure range, gain codes, facing, rotation and the lens.
What it does not say comes from two kinds of file:

| File | Holds | Comes with |
|---|---|---|
| `/usr/share/braun/sensors/<driver>.toml` | A sensor model's black and white level, how its gain codes map to gain, the most gain auto exposure uses | braun (`sensors/`) |
| `braun/<id>.toml` in the boot image's tail | One phone's camera: its role, how wide it sees, a rotation where the device tree is wrong, the focus travel, the illuminant locus, colour matrices and lens shading | the device (`devices/<codename>/boot/tail/braun/`); `/etc/braun/<id>.toml` overrides it |

A camera's id is its driver's name, with the sensor's address after a `-`
when a phone has two of the same sensor. A camera without a calibration
file still works, untuned: grey world white balance, the raw colours, no
lens shading. A sensor without a profile gets black 64, white 1000, and a
linear gain whose least code is 1x. `braunctl list` shows what braun
assumed for each camera.

A sensor profile:

```toml
# Sony IMX890. Gain is 16384 / (16384 - code), as libcamera's helper has it.
black = 64
white = 1000
analogue_gain = { m0 = 0, c0 = 16384, m1 = -1, c1 = 16384 }
max_gain = 16
```

`analogue_gain` is gain = (m0 × code + c0) / (m1 × code + c1), as SMIA
sensors describe it. A calibration file:

```toml
role = "main"            # main, ultrawide, telephoto or auxiliary
zoom = 1.0               # the main camera's zoom that shows what this one does
rotation = 270           # optional, as camera_sensor_rotation states it

[focus]
travel = [0x500, 0xc00]  # what the sweep covers
start = 0x700            # where the lens waits for the first sweep

[[locus]]                # the light's colour, warm to cool
ct = 2300.0
rg = 1.0038
bg = 0.3092

[[ccm]]                  # colour matrices, warm to cool
ct = 2300.0
m = [...]                # 9 values, row by row

[[shading]]              # lens shading gains, 17 x 13, warm to cool
ct = 2300.0
red = [...]
green = [...]
blue = [...]
```

## Preview

Every frame becomes an upright BGRA preview up to 1024 cells across, one
2x2 cell per pixel, then lens shading, white balance, the colour matrix
with the look, and the tone. The same pass gathers the statistics:

- **Lens shading:** the calibration's gain maps, interpolated in mired
  between colour temperatures. They are applied fully until the scene needs
  digital gain; then they dim, to the power 0.4 at 8x digital gain, so the
  corners do not show the noise they lift.
- **Auto exposure:** meters the mean linear luminance at 18% grey, and lets
  at most 4% of the frame sit above 90% of full scale. It moves by the
  square root of what it asks, at most 1.6x a step, with an 8% dead band,
  every 3 frames. Up to 10 ms the time grows alone, then analogue gain to 4x;
  20 ms go to 8x, 30 ms to the camera's most, and the longest time (33 ms)
  comes last, then digital gain, up to 8x. So a hand or a child in a room
  blurs less, and times that are multiples of 10 ms show no bands under lamps
  on 50 Hz mains. Digital gain lifts shadows and mid tones and leaves the
  sensor's clipping where it is. A tapped point is metered at 85%, over about
  three zones of the white balance grid, whatever clips elsewhere, until focus
  goes back to the middle; a camera without a lens watches the picture for
  that in the same way. `Exposure` moves the target by its stops, and lets
  more of the frame clip.
- **White balance:** a 16x12 grid of zones of unclipped colour sums. Only
  zones within 0.06 of the calibration's locus count, and their grey is
  projected onto the locus. That gives the light's colour temperature. A
  light cooler than 5500 K is made neutral; a warmer one is moved 40% of
  the way toward 5500 K and stays a little warm. Gains and the matrix come
  from that temperature.
- **Look and tone:** fitted to the RedMagic 11 Pro+ on a normally exposed
  scene, block by block. After the matrix, hue 4 degrees toward blue. Then
  each channel goes through a filmic S curve: deep shadows, contrasty mid
  tones, highlights rolling off, and light past clipping reaching white. A
  cell near clipping goes to white only when it is near grey (a light
  source); a saturated colour that clips keeps its colour.
- **Focus:** a contrast sweep where the camera has a lens. Coarse over the
  travel, then fine around the best position. It runs when the camera opens,
  and on every focus request, once the exposure has come to rest. Then the
  preview is watched: when it shows something else or has gone soft, the lens
  climbs from where it stands to the sharpest position nearby, and a focus
  request's point gives way to the middle. The exposure is held meanwhile, and
  a photo waits until it is sharp, at most two seconds. `BRAUN_LOG_FOCUS=1`
  logs what each search measured.
- **Zoom:** crops the middle `1 / zoom` of the frame, in the preview, its
  metering and the photo.

## Video

While a client records, every frame is also rendered as video, on the GPU only
(`video.wgsl`): the middle of what the preview shows at the video's aspect
ratio, scaled between the nearest cells, with the preview's exposure, white
balance, matrix and tone, as NV12 (BT.709, limited range). It stays as the
sensor lies and is not mirrored; `Recording` says how far a player has to turn
it. The largest is 1920x1080. A photo cannot be taken meanwhile: its burst would
stop the video for a second.

braun does not encode. `braun::record`, for clients, does: it puts the frames
and the microphone (`parec`) on one clock and has `ffmpeg` write an MP4 with
libx264 and AAC. `braun --no-video` offers no video.

## Light

A back camera says `light` when the kernel has a `white:flash` LED that braun
may write. `Light(1)` burns it at half its brightness, for a video. With
`Light(2)` it burns at its brightest once a photo has its place, and exposure
and white balance settle in that light first, 10 to 45 frames, then the focus
if the picture changed. `Light(3)` does so only for a photo in the dark: when
the exposure as metered, without the user's correction, is over 300000 us x
gain, about 25 lux for a lens around f/1.8. Pressed as the camera opens, the
photo waits until exposure rests, a second at most.

The photo itself is taken in a pulse of the LED's strobe, as bright and as long
as the kernel allows, when braun may write `flash_brightness`, `flash_timeout`
and `flash_strobe` (`src/pulse.rs`):

1. The sensor is set to the pulse's exposure while the lamp still burns:
   what the lamp added to the scene, eight times over. Two frames later the
   lamp goes out and the strobe on.
2. A frame counts when its rows were all exposed in the pulse, by the frame's
   time: up to 4 frames at that exposure, then up to 4 at 1/8 of it, for what
   is near the phone. The second exposure is asked for after 4 frames or 40% of
   the pulse, and the frames until it has surely landed are left out.
3. The strobe goes off. A frame with a band of rows darker than 0.7 of the
   brightest frame's is left out: a pulse may end early.
4. The photo is metered and white balanced on its own first frame, so the
   planned eight need not be right. The groups are then developed as any.

With a pulse of 384 ms at 30 frames a second that is 4 and 3 frames. Two
pulses are a second apart at least, so the LED gets no more over time than it
is made to burn at steadily. Without those rights, with a fault in
`flash_fault`, or with less than two good frames, the photo is taken in the
lamp's light, as a bracket like any other. `BRAUN_LOG_FLASH=1` logs what was
metered, each frame's time and how many times brighter the pulse was.

A device that is to have the pulse gives the group `video` those three files
with a udev rule, as for `brightness`.

The lamp goes back to what it was, unless someone else has set it since, when
the camera closes for whatever reason, when the client is gone, and when it
has taken no frame for 15 s. What it was is kept in the service's
`RuntimeDirectory`, and `braun --light-off`, the service's `ExecStopPost`, puts
the lamp and the strobe out after a braun that was stopped or killed. Without
that directory no camera has a `light`.

## Photo

A shot takes a bracketed raw burst around the exposure auto exposure chose:

| Group | Exposure | Frames |
|---|---|---|
| Long (shadows) | 2x | 8 |
| Short | 1/4 | 4 |
| Shortest (light sources) | 1/16 | 4 |

That takes about 0.85 s. The burst is then developed on a thread of its
own while the preview goes on:

1. Frames are aligned to the first one, the nearest to the shutter, or, when
   over a quarter of that clipped, to the short group's first. The shift is a
   global one, in whole 2x2 cells, found coarse to fine on log radiance.
   Then each frame is compared with that reference in tiles of 16x16 cells: a
   tile that differs by more than its noise and detail explain shows something
   that moved, and the frame is left out there and around it, so a running
   child is in the photo once.
2. Groups are merged on the raw mosaic in radiance, weighted by exposure x
   frames, leaving out cells that clipped. What clips even in the shortest
   group is held white.
3. Lens shading, as in the preview, then demosaicing (Malvar-He-Cutler).
4. White balance, the digital gain, the matrix and the tone of the
   preview at the shutter, with radiance taken at the preview's exposure,
   so the photo looks like the preview with less noise and more detail.
   The image is turned upright. A front camera's preview is mirrored,
   as a mirror would show it; its photo is not, so text in it reads.

The rows are spread over the cores but two, six at most, at a lower priority
than the preview (`src/bands.rs`); the photo is the same to the last bit
whatever their number. `cargo test --release --lib -- --ignored --nocapture
how_long` measures a whole one.

At most two photos are developed at once, and a second only when memory has
room for it and 300 MB more: a burst of a 12 megapixel camera and its
development take some 600 MB. A further shot waits: its burst and `Captured`
come once there is a place. Shots still waiting when the client closes the
camera are taken first, for up to 15 s, unless another app wants the camera.

Photos are JPEGs at the sensor's full output. A 3072x4096 photo is written
about 2.5 s after the shutter on the 12R and 1.9 s on the RedMagic 11 Pro.

A shot can also keep the raw frame the preview showed at the shutter, for
tuning: packed RAW10 as the sensor sends it, and notes with the sensor,
size, stride, Bayer order, black level, exposure, white balance gains,
colour temperature and matrix.

## Build and install

```sh
make
make check
sudo make install
sudo systemd-sysusers
```

`build-aarch64.sh` cross-builds for the phones against the workspace
sysroot; then `make install BIN=target/aarch64-unknown-linux-gnu/release`.
braun starts on the first call, through D-Bus activation.

## API

System bus name `org.braun`, object `/org/braun`, interface
`org.braun.Camera1`. `Connect` lets in whoever may open the camera nodes:
root, the `video` group, and the user of an active local session.

| Member | Type | Meaning |
|---|---|---|
| `Cameras` | `aa{sv}` | Each camera: `id`, `name`, `facing` (`front`, `back`, `external`), `role` (empty when the device does not say), `zoom` (only when the device says; 1 for the main camera), `width` and `height` upright, `lens` (it can focus), `tuned` (it has a calibration), `video` (it can record), `light` (it has a lamp) |
| `Connect()` | `h` | A session socket of the caller's own |

A session is a `SOCK_SEQPACKET` socket, one message a packet,
little-endian, the first byte its kind. File descriptors travel beside a
message. `braun::client` speaks it; `braun::proto` has the encoding.

| Request | Meaning |
|---|---|
| `Open(id)` | Open camera `id` and stream it |
| `Close` | Close the camera |
| `Focus(x, y)` | Focus on this point of the preview, 0 to 1 across and down, and meter the light there |
| `Zoom(zoom)` | Crop the middle `1 / zoom` of the frame |
| `Shoot(shot)` with a file, or a file, a raw file and a notes file | Take photo `shot` into the file |
| `Shoot(shot)` with `width` and `height` after the shot, and a file | Take photo `shot` into the file at that size: the middle of the frame at its aspect ratio, scaled |
| `Release(slot)` | The preview in `slot` is read |
| `Record(width, height)` | Send every frame as video too, at this size as the sensor lies; `Record(0, 0)` stops |
| `ReleaseVideo(slot)` | The video frame in `slot` is read |
| `Exposure(stops)` | Expose this much more or less than metered, -2 to 2 stops; each camera opens at 0 |
| `Light(light)` | The lamp: 0 off, 1 on, 2 a flash for each photo, 3 a flash for each photo in the dark; each camera opens with it off |

| Reply | Meaning |
|---|---|
| `Opened(width, height, lens, slots, slot_bytes)` with a memfd | The camera is open; previews come in `slots` slots of the memfd |
| `Frame(slot, width, height, sequence)` | A BGRA preview in `slot`, rows packed. braun skips a frame while every slot is unread |
| `Captured(shot)` | The burst is in; the photo is developing |
| `Saved(shot)` | The photo is written |
| `Failed(shot, text)` | Photo `shot` failed; for 0, the camera did and is closed |
| `Recording(width, height, rotation, slots, slot_bytes)` with a memfd | Video frames come in `slots` slots of the memfd, NV12, rows packed; a player turns them `rotation` degrees clockwise |
| `Video(slot, time)` | A video frame in `slot`, taken at `time` microseconds of the monotonic clock. braun leaves a frame out while every slot is unread |
| `RecordFailed(text)` | No video, or no more of it; the camera goes on |

One camera streams at a time. The session that opens one last takes it,
and the one streaming hears `Failed(0, "another app took the camera")`.

```sh
braunctl list
braunctl cameras
braunctl preview ov50e40 frame.ppm
braunctl shot ov50e40 photo.jpg --exposure=1 --meter=0.5,0.3 --flash
braunctl record ov50e40 video.mp4 10
```

`list` finds the cameras itself, without the daemon; the others go through
it. `preview` and `shot` stream 60 frames first, so exposure, white balance
and focus settle.

## Devices

| Device | Cameras |
|---|---|
| `aston` (OnePlus 12R) | IMX890 main with DW9719 focus, S5K3P9 front, both calibrated from the stock tuning; IMX355 ultrawide, untuned |
| `nx809j` (RedMagic 11 Pro) | OV50E40 main with DW9785 focus, OV50D40 ultrawide, OV02F10 auxiliary, OV16A1Q front; untuned |
