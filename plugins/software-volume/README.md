# Software Volume & Balance (`org.resonance.dsp.software-volume`)

64-bit logarithmic software volume control (0–100%), mute toggle, and stereo Left/Right balance attenuation running inside Resonance's isolated WebAssembly sandbox.

## Settings

- `volume` (`0`–`100`, default `80`): Perceptual quadratic volume taper (`(volume / 100)^2`).
- `muted` (`bool`, default `false`): Clean digital mute.
- `balance` (`-100`–`100`, default `0`): Stereo left/right attenuation balance.

## Pack Standalone `.rplugin`

```bash
resonance-cli plugin pack plugins/software-volume software-volume.rplugin
```
