# Headphone Crossfeed (`org.resonance.dsp.headphone-crossfeed`)

64-bit Bauer stereophonic-to-binaural (BS2B) low-pass interaural crossfeed that simulates a natural stereo speaker listening experience on headphones.

## Settings

- `feed_level` (`0.05`–`0.50`, step `0.05`, default `0.30`): Linear interaural crossfeed blend ratio.
- `cutoff_hz` (`400`–`1200 Hz`, step `50`, default `700 Hz`): Crossfeed low-pass corner frequency.

## Pack Standalone `.rplugin`

```bash
resonance-cli plugin pack plugins/headphone-crossfeed headphone-crossfeed.rplugin
```
