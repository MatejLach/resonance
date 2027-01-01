# 2x Linear-Phase Upsampler (`org.resonance.dsp.upsampler`)

64-bit linear-phase 2x upsampler (e.g. `44.1 → 88.2 kHz`, `48 → 96 kHz`) using Resonance's ABI v1 variable-rate DSP output negotiation.

## Settings

- `factor` (`1`–`2`, step `1`, default `2`): Integer oversampling multiplier (`1` = pass-through, `2` = 2x upsampling).
- `max_rate` (`44100`–`768000 Hz`, step `44100`, default `384000 Hz`): Maximum target output sample rate ceiling; tracks whose upsampled rate would exceed `max_rate` remain at their native rate.

## Pack Standalone `.rplugin`

```bash
resonance-cli plugin pack plugins/upsampler upsampler.rplugin
```
