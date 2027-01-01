# 2-Band Tone & Preamp EQ (`org.resonance.dsp.tone-eq`)

64-bit Bass and Treble shelving equalizer with configurable digital headroom preamp.

## Settings

- `preamp` (`0.25` to `1.0`, step `0.05`, default `0.85`): Linear headroom gain multiplier applied before tone shaping.
- `bass` (`0.5` to `1.5`, step `0.05`, default `1.0`): Linear low-shelf bass gain multiplier (`< 1.0` cuts, `> 1.0` boosts).
- `treble` (`0.5` to `1.5`, step `0.05`, default `1.0`): Linear high-shelf treble gain multiplier (`< 1.0` cuts, `> 1.0` boosts).

## Pack Standalone `.rplugin`

```bash
resonance-cli plugin pack plugins/tone-eq tone-eq.rplugin
```
