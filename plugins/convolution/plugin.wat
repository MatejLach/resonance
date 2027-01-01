(module
  (import "resonance" "blob_len" (func $blob_len (param i32 i32) (result i32)))
  (import "resonance" "blob_read" (func $blob_read (param i32 i32 i32 i32 i32) (result i32)))
  (import "resonance" "dsp_convolve_f64" (func $convolve (param i32 i32 i32 i32 i32) (result i32)))

  (memory (export "memory") 32)

  (data (i32.const 0) "64-bit FFT FIR Convolution Engine")
  (data (i32.const 64) "ir_file")
  (data (i32.const 80) "\"wet_mix\":")
  (data (i32.const 96) "\"preamp_db\":")

  (global $heap (mut i32) (i32.const 1179648)) ;; 0x120000
  (global $ir_len (mut i32) (i32.const 1))
  (global $wet (mut f64) (f64.const 1.0))
  (global $preamp (mut f64) (f64.const 1.0))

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

  (func $zero_tails
    (local $i i32)
    (local.set $i (i32.const 0))
    (block $done
      (loop $lp
        (br_if $done (i32.ge_u (local.get $i) (i32.const 8192)))
        (f64.store (i32.add (i32.const 135168) (i32.shl (local.get $i) (i32.const 3))) (f64.const 0.0))
        (f64.store (i32.add (i32.const 200704) (i32.shl (local.get $i) (i32.const 3))) (f64.const 0.0))
        (local.set $i (i32.add (local.get $i) (i32.const 1)))
        (br $lp)
      )
    )
  )

  (func (export "res_dsp_reset")
    (call $zero_tails)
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

  (func $parse_f64 (param $ptr i32) (param $end i32) (result f64)
    (local $p i32) (local $neg i32) (local $acc f64) (local $frac f64) (local $c i32)
    (local.set $p (local.get $ptr))
    (local.set $neg (i32.const 0))
    (local.set $acc (f64.const 0.0))
    (block $ws
      (loop $wlp
        (br_if $ws (i32.ge_u (local.get $p) (local.get $end)))
        (local.set $c (i32.load8_u (local.get $p)))
        (br_if $ws (i32.ne (local.get $c) (i32.const 32)))
        (local.set $p (i32.add (local.get $p) (i32.const 1)))
        (br $wlp)
      )
    )
    (if (i32.lt_u (local.get $p) (local.get $end))
      (then
        (if (i32.eq (i32.load8_u (local.get $p)) (i32.const 45))
          (then
            (local.set $neg (i32.const 1))
            (local.set $p (i32.add (local.get $p) (i32.const 1)))
          )
        )
      )
    )
    (block $int_done
      (loop $ilp
        (br_if $int_done (i32.ge_u (local.get $p) (local.get $end)))
        (local.set $c (i32.load8_u (local.get $p)))
        (br_if $int_done (i32.or (i32.lt_u (local.get $c) (i32.const 48)) (i32.gt_u (local.get $c) (i32.const 57))))
        (local.set $acc (f64.add (f64.mul (local.get $acc) (f64.const 10.0)) (f64.convert_i32_u (i32.sub (local.get $c) (i32.const 48)))))
        (local.set $p (i32.add (local.get $p) (i32.const 1)))
        (br $ilp)
      )
    )
    (if (i32.and (i32.lt_u (local.get $p) (local.get $end)) (i32.eq (i32.load8_u (local.get $p)) (i32.const 46)))
      (then
        (local.set $p (i32.add (local.get $p) (i32.const 1)))
        (local.set $frac (f64.const 0.1))
        (block $f_done
          (loop $flp
            (br_if $f_done (i32.ge_u (local.get $p) (local.get $end)))
            (local.set $c (i32.load8_u (local.get $p)))
            (br_if $f_done (i32.or (i32.lt_u (local.get $c) (i32.const 48)) (i32.gt_u (local.get $c) (i32.const 57))))
            (local.set $acc (f64.add (local.get $acc) (f64.mul (f64.convert_i32_u (i32.sub (local.get $c) (i32.const 48))) (local.get $frac))))
            (local.set $frac (f64.mul (local.get $frac) (f64.const 0.1)))
            (local.set $p (i32.add (local.get $p) (i32.const 1)))
            (br $flp)
          )
        )
      )
    )
    (if (result f64) (local.get $neg) (then (f64.neg (local.get $acc))) (else (local.get $acc)))
  )

  ;; Compute 10^(db/20) = exp(db * ln(10)/20) via 18-term Taylor series
  (func $db_to_gain (param $db f64) (result f64)
    (local $x f64) (local $term f64) (local $sum f64) (local $k i32)
    (local.set $x (f64.mul (local.get $db) (f64.const 0.11512925464970229)))
    (local.set $sum (f64.const 1.0))
    (local.set $term (f64.const 1.0))
    (local.set $k (i32.const 1))
    (block $done
      (loop $lp
        (br_if $done (i32.gt_s (local.get $k) (i32.const 18)))
        (local.set $term (f64.div (f64.mul (local.get $term) (local.get $x)) (f64.convert_i32_s (local.get $k))))
        (local.set $sum (f64.add (local.get $sum) (local.get $term)))
        (local.set $k (i32.add (local.get $k) (i32.const 1)))
        (br $lp)
      )
    )
    (f64.max (f64.const 0.0) (f64.min (f64.const 1.0) (local.get $sum)))
  )

  (func $decode_wav_sample (param $off i32) (param $bits i32) (param $fmt i32) (result f64)
    (local $v i32)
    (if (i32.eq (local.get $bits) (i32.const 16))
      (then (return (f64.div (f64.convert_i32_s (i32.load16_s (local.get $off))) (f64.const 32768.0))))
    )
    (if (i32.eq (local.get $bits) (i32.const 24))
      (then
        (local.set $v
          (i32.or
            (i32.load8_u (local.get $off))
            (i32.or
              (i32.shl (i32.load8_u (i32.add (local.get $off) (i32.const 1))) (i32.const 8))
              (i32.shl (i32.load8_s (i32.add (local.get $off) (i32.const 2))) (i32.const 16)))))
        (return (f64.div (f64.convert_i32_s (local.get $v)) (f64.const 8388608.0)))
      )
    )
    (if (i32.eq (local.get $bits) (i32.const 32))
      (then
        (if (i32.eq (local.get $fmt) (i32.const 3))
          (then (return (f64.promote_f32 (f32.load (local.get $off)))))
          (else (return (f64.div (f64.convert_i32_s (i32.load (local.get $off))) (f64.const 2147483648.0))))
        )
      )
    )
    (f64.const 0.0)
  )

  ;; Parse uploaded WAV or raw f64 IR blob into ir_l (0x001000) and ir_r (0x011000)
  (func $load_ir_blob
    (local $blen i32) (local $read_n i32) (local $base i32)
    (local $pos i32) (local $ck_id i32) (local $ck_sz i32)
    (local $fmt_code i32) (local $wav_ch i32) (local $bits i32)
    (local $data_off i32) (local $data_len i32)
    (local $bps i32) (local $frame_sz i32) (local $taps i32) (local $i i32)
    (local $off i32) (local $s_l f64) (local $s_r f64)

    ;; Default fallback: unity 1-tap impulse [1.0]
    (global.set $ir_len (i32.const 1))
    (f64.store (i32.const 4096) (f64.const 1.0))
    (f64.store (i32.const 69632) (f64.const 1.0))

    (local.set $blen (call $blob_len (i32.const 64) (i32.const 7)))
    (if (i32.le_s (local.get $blen) (i32.const 0)) (then (return)))

    (local.set $base (i32.const 593920)) ;; 0x091000 blob_scratch
    (if (i32.gt_s (local.get $blen) (i32.const 524288))
      (then (local.set $blen (i32.const 524288)))
    )
    (local.set $read_n (call $blob_read (i32.const 64) (i32.const 7) (i32.const 0) (local.get $base) (local.get $blen)))
    (if (i32.le_s (local.get $read_n) (i32.const 0)) (then (return)))

    ;; Check RIFF....WAVE header
    (if (i32.and
          (i32.ge_s (local.get $read_n) (i32.const 44))
          (i32.and
            (i32.eq (i32.load (local.get $base)) (i32.const 1179011410)) ;; "RIFF"
            (i32.eq (i32.load (i32.add (local.get $base) (i32.const 8))) (i32.const 1163280727)))) ;; "WAVE"
      (then
        (local.set $fmt_code (i32.const 1))
        (local.set $wav_ch (i32.const 1))
        (local.set $bits (i32.const 16))
        (local.set $data_off (i32.const 0))
        (local.set $data_len (i32.const 0))
        (local.set $pos (i32.const 12))
        (block $scan_done
          (loop $scan_lp
            (br_if $scan_done (i32.gt_s (i32.add (local.get $pos) (i32.const 8)) (local.get $read_n)))
            (local.set $ck_id (i32.load (i32.add (local.get $base) (local.get $pos))))
            (local.set $ck_sz (i32.load (i32.add (local.get $base) (i32.add (local.get $pos) (i32.const 4)))))
            (if (i32.eq (local.get $ck_id) (i32.const 544501094)) ;; "fmt "
              (then
                (local.set $fmt_code (i32.load16_u (i32.add (local.get $base) (i32.add (local.get $pos) (i32.const 8)))))
                (local.set $wav_ch (i32.load16_u (i32.add (local.get $base) (i32.add (local.get $pos) (i32.const 10)))))
                (local.set $bits (i32.load16_u (i32.add (local.get $base) (i32.add (local.get $pos) (i32.const 22)))))
              )
            )
            (if (i32.eq (local.get $ck_id) (i32.const 1635017060)) ;; "data"
              (then
                (local.set $data_off (i32.add (local.get $pos) (i32.const 8)))
                (local.set $data_len (local.get $ck_sz))
                (br $scan_done)
              )
            )
            (local.set $pos (i32.add (local.get $pos) (i32.add (i32.const 8) (local.get $ck_sz))))
            (if (i32.and (local.get $pos) (i32.const 1)) (then (local.set $pos (i32.add (local.get $pos) (i32.const 1)))))
            (br $scan_lp)
          )
        )
        (if (i32.or (i32.le_s (local.get $data_off) (i32.const 0)) (i32.le_s (local.get $wav_ch) (i32.const 0)))
          (then (return))
        )
        (if (i32.gt_s (i32.add (local.get $data_off) (local.get $data_len)) (local.get $read_n))
          (then (local.set $data_len (i32.sub (local.get $read_n) (local.get $data_off))))
        )
        (local.set $bps (i32.div_u (local.get $bits) (i32.const 8)))
        (if (i32.le_s (local.get $bps) (i32.const 0)) (then (return)))
        (local.set $frame_sz (i32.mul (local.get $bps) (local.get $wav_ch)))
        (local.set $taps (i32.div_u (local.get $data_len) (local.get $frame_sz)))
        (if (i32.gt_s (local.get $taps) (i32.const 8192)) (then (local.set $taps (i32.const 8192))))
        (if (i32.le_s (local.get $taps) (i32.const 0)) (then (return)))

        (local.set $i (i32.const 0))
        (block $dec_done
          (loop $dec_lp
            (br_if $dec_done (i32.ge_s (local.get $i) (local.get $taps)))
            (local.set $off (i32.add (local.get $base) (i32.add (local.get $data_off) (i32.mul (local.get $i) (local.get $frame_sz)))))
            (local.set $s_l (call $decode_wav_sample (local.get $off) (local.get $bits) (local.get $fmt_code)))
            (if (i32.ge_s (local.get $wav_ch) (i32.const 2))
              (then (local.set $s_r (call $decode_wav_sample (i32.add (local.get $off) (local.get $bps)) (local.get $bits) (local.get $fmt_code))))
              (else (local.set $s_r (local.get $s_l)))
            )
            (f64.store (i32.add (i32.const 4096) (i32.shl (local.get $i) (i32.const 3))) (local.get $s_l))
            (f64.store (i32.add (i32.const 69632) (i32.shl (local.get $i) (i32.const 3))) (local.get $s_r))
            (local.set $i (i32.add (local.get $i) (i32.const 1)))
            (br $dec_lp)
          )
        )
        (global.set $ir_len (local.get $taps))
        (return)
      )
    )

    ;; Otherwise treat raw little-endian f64 coefficients as mono FIR impulse response
    (local.set $taps (i32.div_u (local.get $read_n) (i32.const 8)))
    (if (i32.gt_s (local.get $taps) (i32.const 8192)) (then (local.set $taps (i32.const 8192))))
    (if (i32.le_s (local.get $taps) (i32.const 0)) (then (return)))
    (local.set $i (i32.const 0))
    (block $raw_done
      (loop $raw_lp
        (br_if $raw_done (i32.ge_s (local.get $i) (local.get $taps)))
        (local.set $s_l (f64.load (i32.add (local.get $base) (i32.shl (local.get $i) (i32.const 3)))))
        (f64.store (i32.add (i32.const 4096) (i32.shl (local.get $i) (i32.const 3))) (local.get $s_l))
        (f64.store (i32.add (i32.const 69632) (i32.shl (local.get $i) (i32.const 3))) (local.get $s_l))
        (local.set $i (i32.add (local.get $i) (i32.const 1)))
        (br $raw_lp)
      )
    )
    (global.set $ir_len (local.get $taps))
  )

  (func (export "res_dsp_configure") (param $ptr i32) (param $len i32) (result i32)
    (local $pos i32) (local $v f64)
    (local.set $pos (call $find_key (local.get $ptr) (local.get $len) (i32.const 80) (i32.const 10)))
    (if (i32.ge_s (local.get $pos) (i32.const 0))
      (then
        (local.set $v (call $parse_f64 (i32.add (local.get $ptr) (local.get $pos)) (i32.add (local.get $ptr) (local.get $len))))
        (global.set $wet (f64.max (f64.const 0.0) (f64.min (f64.const 1.0) (f64.div (local.get $v) (f64.const 100.0)))))
      )
    )
    (local.set $pos (call $find_key (local.get $ptr) (local.get $len) (i32.const 96) (i32.const 12)))
    (if (i32.ge_s (local.get $pos) (i32.const 0))
      (then
        (local.set $v (call $parse_f64 (i32.add (local.get $ptr) (local.get $pos)) (i32.add (local.get $ptr) (local.get $len))))
        (global.set $preamp (call $db_to_gain (local.get $v)))
      )
    )
    (call $load_ir_blob)
    (call $zero_tails)
    (i32.const 0)
  )

  (func (export "res_dsp_describe_stage") (param $out i32) (param $cap i32) (result i32)
    (local $i i32)
    (if (i32.lt_s (local.get $cap) (i32.const 33)) (then (return (i32.const 0))))
    (local.set $i (i32.const 0))
    (block $done
      (loop $lp
        (br_if $done (i32.ge_u (local.get $i) (i32.const 33)))
        (i32.store8 (i32.add (local.get $out) (local.get $i)) (i32.load8_u (local.get $i)))
        (local.set $i (i32.add (local.get $i) (i32.const 1)))
        (br $lp)
      )
    )
    (i32.const 33)
  )

  (func $process_channel
    (param $buf i32) (param $frames i32) (param $ch_idx i32) (param $ir_ptr i32) (param $tail_ptr i32)
    (result i32)
    (local $i i32) (local $k i32) (local $tail_len i32) (local $rc i32)
    (local $wet_s f64) (local $dry_s f64) (local $out_s f64) (local $carry f64)
    (local $ch_in i32) (local $conv_out i32)

    (local.set $ch_in (i32.const 266240))    ;; 0x041000
    (local.set $conv_out (i32.const 397312)) ;; 0x061000
    (local.set $tail_len (i32.sub (global.get $ir_len) (i32.const 1)))

    (local.set $i (i32.const 0))
    (block $de_done
      (loop $de_lp
        (br_if $de_done (i32.ge_s (local.get $i) (local.get $frames)))
        (f64.store
          (i32.add (local.get $ch_in) (i32.shl (local.get $i) (i32.const 3)))
          (f64.load (i32.add (local.get $buf)
            (i32.add (i32.shl (local.get $i) (i32.const 4)) (i32.shl (local.get $ch_idx) (i32.const 3))))))
        (local.set $i (i32.add (local.get $i) (i32.const 1)))
        (br $de_lp)
      )
    )

    ;; Execute host-accelerated native 64-bit FFT linear convolution!
    (local.set $rc (call $convolve (local.get $ch_in) (local.get $frames) (local.get $ir_ptr) (global.get $ir_len) (local.get $conv_out)))
    (if (i32.lt_s (local.get $rc) (i32.const 0)) (then (return (local.get $rc))))

    (local.set $i (i32.const 0))
    (block $oa_done
      (loop $oa_lp
        (br_if $oa_done (i32.ge_s (local.get $i) (local.get $frames)))
        (local.set $wet_s (f64.load (i32.add (local.get $conv_out) (i32.shl (local.get $i) (i32.const 3)))))
        (if (i32.lt_s (local.get $i) (local.get $tail_len))
          (then
            (local.set $wet_s (f64.add (local.get $wet_s) (f64.load (i32.add (local.get $tail_ptr) (i32.shl (local.get $i) (i32.const 3))))))
          )
        )
        (local.set $dry_s (f64.load (i32.add (local.get $ch_in) (i32.shl (local.get $i) (i32.const 3)))))
        (local.set $out_s
          (f64.mul (global.get $preamp)
            (f64.add
              (f64.mul (global.get $wet) (local.get $wet_s))
              (f64.mul (f64.sub (f64.const 1.0) (global.get $wet)) (local.get $dry_s)))))
        (f64.store
          (i32.add (local.get $buf)
            (i32.add (i32.shl (local.get $i) (i32.const 4)) (i32.shl (local.get $ch_idx) (i32.const 3))))
          (local.get $out_s))
        (local.set $i (i32.add (local.get $i) (i32.const 1)))
        (br $oa_lp)
      )
    )

    ;; Save next overlap-add tail (alias-safe ascending loop since frames + k > k)
    (local.set $k (i32.const 0))
    (block $t_done
      (loop $t_lp
        (br_if $t_done (i32.ge_s (local.get $k) (local.get $tail_len)))
        (if (i32.lt_s (i32.add (local.get $frames) (local.get $k)) (local.get $tail_len))
          (then
            (local.set $carry (f64.load (i32.add (local.get $tail_ptr) (i32.shl (i32.add (local.get $frames) (local.get $k)) (i32.const 3)))))
          )
          (else (local.set $carry (f64.const 0.0)))
        )
        (f64.store
          (i32.add (local.get $tail_ptr) (i32.shl (local.get $k) (i32.const 3)))
          (f64.add
            (f64.load (i32.add (local.get $conv_out) (i32.shl (i32.add (local.get $frames) (local.get $k)) (i32.const 3))))
            (local.get $carry)))
        (local.set $k (i32.add (local.get $k) (i32.const 1)))
        (br $t_lp)
      )
    )
    (i32.const 0)
  )

  (func (export "res_dsp_process_f64") (param $buf i32) (param $frames i32) (param $channels i32) (param $rate i32) (result i32)
    (local $rc i32)
    (if (i32.or (i32.ne (local.get $channels) (i32.const 2)) (i32.le_s (local.get $frames) (i32.const 0)))
      (then (return (i32.const 0)))
    )
    (if (i32.gt_s (local.get $frames) (i32.const 16384))
      (then (return (i32.const -2)))
    )
    (local.set $rc (call $process_channel (local.get $buf) (local.get $frames) (i32.const 0) (i32.const 4096) (i32.const 135168)))
    (if (i32.lt_s (local.get $rc) (i32.const 0)) (then (return (local.get $rc))))
    (call $process_channel (local.get $buf) (local.get $frames) (i32.const 1) (i32.const 69632) (i32.const 200704))
  )
)
