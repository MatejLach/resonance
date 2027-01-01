(module
  (memory (export "memory") 8)

  (data (i32.const 0) "2x Linear-Phase Upsampler (SRC)")
  (data (i32.const 64) "\"factor\":")
  (data (i32.const 80) "\"max_rate\":")
  (data (i32.const 128) "{\"sample_rate\":")

  (global $heap (mut i32) (i32.const 4096))
  (global $factor (mut i32) (i32.const 2))
  (global $max_rate (mut i32) (i32.const 384000))

  (func (export "res_api_version") (result i32) i32.const 1)

  (func (export "res_alloc") (param $len i32) (result i32)
    (local $ptr i32) (local $end i32) (local $needed i32) (local $cur i32)
    (local.set $ptr (i32.and (i32.add (global.get $heap) (i32.const 7)) (i32.const -8)))
    (local.set $end (i32.add (local.get $ptr) (local.get $len)))
    (local.set $cur (memory.size))
    (local.set $needed (i32.shr_u (i32.add (local.get $end) (i32.const 65535)) (i32.const 16)))
    (if (i32.gt_u (local.get $needed) (local.get $cur))
      (then (drop (memory.grow (i32.sub (local.get $needed) (local.get $cur)))))
    )
    (global.set $heap (local.get $end))
    (local.get $ptr)
  )

  (func (export "res_dealloc") (param $ptr i32) (param $len i32)
    (if (i32.eq (i32.add (local.get $ptr) (local.get $len)) (global.get $heap))
      (then (global.set $heap (local.get $ptr)))
    )
  )

  (func (export "res_dsp_reset")
    (local $i i32)
    (local.set $i (i32.const 0))
    (block $done
      (loop $lp
        (br_if $done (i32.ge_u (local.get $i) (i32.const 24)))
        (f64.store (i32.add (i32.const 256) (i32.shl (local.get $i) (i32.const 3))) (f64.const 0.0))
        (local.set $i (i32.add (local.get $i) (i32.const 1)))
        (br $lp)
      )
    )
  )

  (func $find_key (param $h i32) (param $hlen i32) (param $n i32) (param $nlen i32) (result i32)
    (local $i i32) (local $j i32) (local $limit i32)
    (if (i32.gt_s (local.get $nlen) (local.get $hlen)) (then (return (i32.const -1))))
    (local.set $limit (i32.sub (local.get $hlen) (local.get $nlen)))
    (local.set $i (i32.const 0))
    (block $outer
      (loop $olp
        (br_if $outer (i32.gt_s (local.get $i) (local.get $limit)))
        (local.set $j (i32.const 0))
        (block $inner
          (loop $ilp
            (br_if $inner (i32.ge_s (local.get $j) (local.get $nlen)))
            (if (i32.ne
                  (i32.load8_u (i32.add (local.get $h) (i32.add (local.get $i) (local.get $j))))
                  (i32.load8_u (i32.add (local.get $n) (local.get $j))))
              (then (br $inner))
            )
            (local.set $j (i32.add (local.get $j) (i32.const 1)))
            (br $ilp)
          )
        )
        (if (i32.eq (local.get $j) (local.get $nlen))
          (then (return (i32.add (local.get $i) (local.get $nlen))))
        )
        (local.set $i (i32.add (local.get $i) (i32.const 1)))
        (br $olp)
      )
    )
    (i32.const -1)
  )

  (func $parse_int (param $ptr i32) (param $end i32) (result i32)
    (local $p i32) (local $acc i32) (local $c i32)
    (local.set $p (local.get $ptr))
    (local.set $acc (i32.const 0))
    (block $ws
      (loop $wlp
        (br_if $ws (i32.ge_u (local.get $p) (local.get $end)))
        (local.set $c (i32.load8_u (local.get $p)))
        (br_if $ws (i32.ne (local.get $c) (i32.const 32)))
        (local.set $p (i32.add (local.get $p) (i32.const 1)))
        (br $wlp)
      )
    )
    (block $dig
      (loop $dlp
        (br_if $dig (i32.ge_u (local.get $p) (local.get $end)))
        (local.set $c (i32.load8_u (local.get $p)))
        (br_if $dig (i32.or (i32.lt_u (local.get $c) (i32.const 48)) (i32.gt_u (local.get $c) (i32.const 57))))
        (local.set $acc (i32.add (i32.mul (local.get $acc) (i32.const 10)) (i32.sub (local.get $c) (i32.const 48))))
        (local.set $p (i32.add (local.get $p) (i32.const 1)))
        (br $dlp)
      )
    )
    (local.get $acc)
  )

  (func (export "res_dsp_configure") (param $ptr i32) (param $len i32) (result i32)
    (local $pos i32) (local $val i32)
    (local.set $pos (call $find_key (local.get $ptr) (local.get $len) (i32.const 64) (i32.const 9)))
    (if (i32.ge_s (local.get $pos) (i32.const 0))
      (then
        (local.set $val (call $parse_int (i32.add (local.get $ptr) (local.get $pos)) (i32.add (local.get $ptr) (local.get $len))))
        (if (i32.eq (local.get $val) (i32.const 1))
          (then (global.set $factor (i32.const 1)))
          (else (global.set $factor (i32.const 2)))
        )
      )
    )
    (local.set $pos (call $find_key (local.get $ptr) (local.get $len) (i32.const 80) (i32.const 11)))
    (if (i32.ge_s (local.get $pos) (i32.const 0))
      (then
        (local.set $val (call $parse_int (i32.add (local.get $ptr) (local.get $pos)) (i32.add (local.get $ptr) (local.get $len))))
        (if (i32.ge_s (local.get $val) (i32.const 44100))
          (then (global.set $max_rate (local.get $val)))
        )
      )
    )
    (i32.const 0)
  )

  (func (export "res_dsp_describe_stage") (param $out i32) (param $cap i32) (result i32)
    (local $i i32)
    (if (i32.lt_s (local.get $cap) (i32.const 31)) (then (return (i32.const 0))))
    (local.set $i (i32.const 0))
    (block $done
      (loop $lp
        (br_if $done (i32.ge_u (local.get $i) (i32.const 31)))
        (i32.store8 (i32.add (local.get $out) (local.get $i)) (i32.load8_u (local.get $i)))
        (local.set $i (i32.add (local.get $i) (i32.const 1)))
        (br $lp)
      )
    )
    (i32.const 31)
  )

  ;; negotiate 2x output sample rate when enabled and within max_rate
  (func (export "res_dsp_negotiate_output")
    (param $in_rate i32) (param $in_ch i32) (param $in_bits i32) (param $out i32) (param $cap i32)
    (result i32)
    (local $target i32) (local $i i32) (local $n i32) (local $dcount i32) (local $pos i32)
    (if (i32.ne (global.get $factor) (i32.const 2)) (then (return (i32.const 0))))
    (local.set $target (i32.mul (local.get $in_rate) (i32.const 2)))
    (if (i32.gt_s (local.get $target) (global.get $max_rate)) (then (return (i32.const 0))))
    (if (i32.lt_s (local.get $cap) (i32.const 40)) (then (return (i32.const -2))))

    ;; Write prefix "{\"sample_rate\":" (15 bytes from offset 128)
    (local.set $i (i32.const 0))
    (block $p_done
      (loop $p_lp
        (br_if $p_done (i32.ge_u (local.get $i) (i32.const 15)))
        (i32.store8 (i32.add (local.get $out) (local.get $i)) (i32.load8_u (i32.add (i32.const 128) (local.get $i))))
        (local.set $i (i32.add (local.get $i) (i32.const 1)))
        (br $p_lp)
      )
    )
    ;; Format target integer into scratch[512..] in reverse
    (local.set $n (local.get $target))
    (local.set $dcount (i32.const 0))
    (block $d_done
      (loop $d_lp
        (br_if $d_done (i32.le_s (local.get $n) (i32.const 0)))
        (i32.store8 (i32.add (i32.const 512) (local.get $dcount)) (i32.add (i32.const 48) (i32.rem_u (local.get $n) (i32.const 10))))
        (local.set $n (i32.div_u (local.get $n) (i32.const 10)))
        (local.set $dcount (i32.add (local.get $dcount) (i32.const 1)))
        (br $d_lp)
      )
    )
    (local.set $pos (i32.const 15))
    (local.set $i (local.get $dcount))
    (block $c_done
      (loop $c_lp
        (br_if $c_done (i32.le_s (local.get $i) (i32.const 0)))
        (local.set $i (i32.sub (local.get $i) (i32.const 1)))
        (i32.store8 (i32.add (local.get $out) (local.get $pos)) (i32.load8_u (i32.add (i32.const 512) (local.get $i))))
        (local.set $pos (i32.add (local.get $pos) (i32.const 1)))
        (br $c_lp)
      )
    )
    ;; Closing '}' (125)
    (i32.store8 (i32.add (local.get $out) (local.get $pos)) (i32.const 125))
    (i32.add (local.get $pos) (i32.const 1))
  )

  ;; 2x linear-phase 4-tap FIR oversampling transform
  (func (export "res_dsp_transform_f64")
    (param $in_ptr i32) (param $in_frames i32) (param $in_ch i32) (param $in_rate i32)
    (param $out_ptr i32) (param $out_cap i32)
    (result i32)
    (local $i i32) (local $c i32) (local $total i32)
    (local $h_base i32) (local $x f64) (local $p2 f64) (local $p1 f64) (local $p0 f64) (local $mid f64)
    (local $even_off i32) (local $odd_off i32)

    ;; Bypass if factor != 2 or rate ceiling exceeded or > 8 channels
    (if (i32.or
          (i32.or (i32.ne (global.get $factor) (i32.const 2))
                  (i32.gt_s (i32.mul (local.get $in_rate) (i32.const 2)) (global.get $max_rate)))
          (i32.gt_s (local.get $in_ch) (i32.const 8)))
      (then
        (if (i32.gt_s (local.get $in_frames) (local.get $out_cap)) (then (return (i32.const -2))))
        (local.set $total (i32.mul (local.get $in_frames) (local.get $in_ch)))
        (local.set $i (i32.const 0))
        (block $cp_done
          (loop $cp_lp
            (br_if $cp_done (i32.ge_s (local.get $i) (local.get $total)))
            (f64.store
              (i32.add (local.get $out_ptr) (i32.shl (local.get $i) (i32.const 3)))
              (f64.load (i32.add (local.get $in_ptr) (i32.shl (local.get $i) (i32.const 3)))))
            (local.set $i (i32.add (local.get $i) (i32.const 1)))
            (br $cp_lp)
          )
        )
        (return (local.get $in_frames))
      )
    )

    ;; 2x upsampling: output frame count = in_frames * 2
    (if (i32.gt_s (i32.shl (local.get $in_frames) (i32.const 1)) (local.get $out_cap))
      (then (return (i32.const -2)))
    )

    (local.set $i (i32.const 0))
    (block $f_done
      (loop $f_lp
        (br_if $f_done (i32.ge_s (local.get $i) (local.get $in_frames)))
        (local.set $c (i32.const 0))
        (block $ch_done
          (loop $ch_lp
            (br_if $ch_done (i32.ge_s (local.get $c) (local.get $in_ch)))
            (local.set $x
              (f64.load (i32.add (local.get $in_ptr)
                (i32.shl (i32.add (i32.mul (local.get $i) (local.get $in_ch)) (local.get $c)) (i32.const 3)))))
            ;; Per-channel history base = 256 + c * 24
            (local.set $h_base (i32.add (i32.const 256) (i32.mul (local.get $c) (i32.const 24))))
            (local.set $p2 (f64.load (local.get $h_base)))
            (local.set $p1 (f64.load (i32.add (local.get $h_base) (i32.const 8))))
            (local.set $p0 (f64.load (i32.add (local.get $h_base) (i32.const 16))))

            ;; Symmetric 4-tap linear-phase midpoint filter: [-1/16, 9/16, 9/16, -1/16]
            (local.set $mid
              (f64.add
                (f64.mul (f64.const 0.5625) (f64.add (local.get $p1) (local.get $p0)))
                (f64.mul (f64.const -0.0625) (f64.add (local.get $p2) (local.get $x)))))

            (local.set $even_off
              (i32.add (local.get $out_ptr)
                (i32.shl (i32.add (i32.mul (i32.shl (local.get $i) (i32.const 1)) (local.get $in_ch)) (local.get $c)) (i32.const 3))))
            (local.set $odd_off
              (i32.add (local.get $out_ptr)
                (i32.shl (i32.add (i32.mul (i32.add (i32.shl (local.get $i) (i32.const 1)) (i32.const 1)) (local.get $in_ch)) (local.get $c)) (i32.const 3))))

            (f64.store (local.get $even_off) (local.get $p1))
            (f64.store (local.get $odd_off) (local.get $mid))

            ;; Advance history window
            (f64.store (local.get $h_base) (local.get $p1))
            (f64.store (i32.add (local.get $h_base) (i32.const 8)) (local.get $p0))
            (f64.store (i32.add (local.get $h_base) (i32.const 16)) (local.get $x))

            (local.set $c (i32.add (local.get $c) (i32.const 1)))
            (br $ch_lp)
          )
        )
        (local.set $i (i32.add (local.get $i) (i32.const 1)))
        (br $f_lp)
      )
    )
    (i32.shl (local.get $in_frames) (i32.const 1))
  )
)
