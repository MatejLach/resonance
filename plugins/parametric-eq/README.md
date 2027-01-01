# 10-Band Parametric Equalizer (`org.resonance.dsp.parametric-eq`)

64-bit 10-band parametric equalizer built against Resonance's Plugin ABI v1 inside the isolated WebAssembly sandbox:

- 10 independent Direct Form II Transposed 64-bit biquad filters (`Peak`, `Low Shelf`, `High Shelf`, `Low Pass`, `High Pass`, `Notch`)
- Master digital headroom preamp
- Declarative `[ui]` layout with interactive GPU frequency-response curve plot, draggable color-coded band handles, mouse-wheel Q adjustment, and compact parametric table
- One-click **Auto Headroom**, **Flatten All**, and **Import AutoEQ / REW** filter text actions

## Pack Standalone `.rplugin`

```bash
resonance-cli plugin pack plugins/parametric-eq parametric-eq.rplugin
```
