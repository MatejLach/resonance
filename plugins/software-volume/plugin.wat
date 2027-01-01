(module
  (memory (export "memory") 4)

  ;; Static stage description string at offset 0
  (data (i32.const 0) "64-bit Software Volume & Balance")
  ;; JSON keys for simple config parsing
  (data (i32.const 64) "\"volume\":")
  (data (i32.const 80) "\"muted\":true")
  (data (i32.const 96) "\"balance\":")

  (global $heap (mut i32) (i32.const 4096))
  (global $gain_l (mut f64) (f64.const 0.64))
  (global $gain_r (mut f64) (f64.const 0.64))

  (func (export "res_api_version") (result i32)
    i32.const 1
  )

  (func (export "res_alloc") (param $len i32) (result i32)
    (local $ptr i32)
    (local $end i32)
    (local $needed_pages i32)
    (local $cur_pages i32)
    ;; Align to 8 bytes for f64 access
    (local.set $ptr (i32.and (i32.add (global.get $heap) (i32.const 7)) (i32.const -8)))
    (local.set $end (i32.add (local.get $ptr) (local.get $len)))
    (local.set $cur_pages (memory.size))
    (local.set $needed_pages (i32.shr_u (i32.add (local.get $end) (i32.const 65535)) (i32.const 16)))
    (if (i32.gt_u (local.get $needed_pages) (local.get $cur_pages))
      (then
        (drop (memory.grow (i32.sub (local.get $needed_pages) (local.get $cur_pages))))
      )
    )
    (global.set $heap (local.get $end))
    (local.get $ptr)
  )

  (func (export "res_dealloc") (param $ptr i32) (param $len i32)
    ;; Reset bump pointer if freeing the tail allocation
    (if (i32.eq (i32.add (local.get $ptr) (local.get $len)) (global.get $heap))
      (then (global.set $heap (local.get $ptr)))
    )
  )

  ;; Helper: find needle (n_ptr, n_len) inside haystack (h_ptr, h_len). Returns offset after needle or -1.
  (func $find_after (param $h_ptr i32) (param $h_len i32) (param $n_ptr i32) (param $n_len i32) (result i32)
    (local $i i32)
    (local $j i32)
    (local $limit i32)
    (local $matched i32)
    (if (i32.lt_s (local.get $h_len) (local.get $n_len))
      (then (return (i32.const -1)))
    )
    (local.set $limit (i32.sub (local.get $h_len) (local.get $n_len)))
    (local.set $i (i32.const 0))
    (block $done
      (loop $outer
        (br_if $done (i32.gt_s (local.get $i) (local.get $limit)))
        (local.set $j (i32.const 0))
        (local.set $matched (i32.const 1))
        (block $inner_done
          (loop $inner
            (br_if $inner_done (i32.ge_s (local.get $j) (local.get $n_len)))
            (if (i32.ne
                  (i32.load8_u (i32.add (local.get $h_ptr) (i32.add (local.get $i) (local.get $j))))
                  (i32.load8_u (i32.add (local.get $n_ptr) (local.get $j))))
              (then
                (local.set $matched (i32.const 0))
                (br $inner_done)
              )
            )
            (local.set $j (i32.add (local.get $j) (i32.const 1)))
            (br $inner)
          )
        )
        (if (local.get $matched)
          (then
            (return (i32.add (local.get $h_ptr) (i32.add (local.get $i) (local.get $n_len))))
          )
        )
        (local.set $i (i32.add (local.get $i) (i32.const 1)))
        (br $outer)
      )
    )
    (i32.const -1)
  )

  ;; Helper: parse signed decimal float starting at $pos up to $end
  (func $parse_f64 (param $pos i32) (param $end i32) (result f64)
    (local $sign f64)
    (local $val f64)
    (local $frac f64)
    (local $in_frac i32)
    (local $ch i32)
    (local.set $sign (f64.const 1.0))
    (local.set $val (f64.const 0.0))
    (local.set $frac (f64.const 0.1))
    (local.set $in_frac (i32.const 0))
    ;; Skip whitespace
    (block $ws_done
      (loop $ws
        (br_if $ws_done (i32.ge_s (local.get $pos) (local.get $end)))
        (local.set $ch (i32.load8_u (local.get $pos)))
        (br_if $ws_done (i32.ne (local.get $ch) (i32.const 32)))
        (local.set $pos (i32.add (local.get $pos) (i32.const 1)))
        (br $ws)
      )
    )
    (if (i32.lt_s (local.get $pos) (local.get $end))
      (then
        (if (i32.eq (i32.load8_u (local.get $pos)) (i32.const 45)) ;; '-'
          (then
            (local.set $sign (f64.const -1.0))
            (local.set $pos (i32.add (local.get $pos) (i32.const 1)))
          )
        )
      )
    )
    (block $num_done
      (loop $num
        (br_if $num_done (i32.ge_s (local.get $pos) (local.get $end)))
        (local.set $ch (i32.load8_u (local.get $pos)))
        (if (i32.eq (local.get $ch) (i32.const 46)) ;; '.'
          (then
            (local.set $in_frac (i32.const 1))
            (local.set $pos (i32.add (local.get $pos) (i32.const 1)))
            (br $num)
          )
        )
        (if (i32.and (i32.ge_u (local.get $ch) (i32.const 48)) (i32.le_u (local.get $ch) (i32.const 57)))
          (then
            (if (local.get $in_frac)
              (then
                (local.set $val
                  (f64.add (local.get $val)
                    (f64.mul (f64.convert_i32_u (i32.sub (local.get $ch) (i32.const 48))) (local.get $frac))))
                (local.set $frac (f64.mul (local.get $frac) (f64.const 0.1)))
              )
              (else
                (local.set $val
                  (f64.add (f64.mul (local.get $val) (f64.const 10.0))
                    (f64.convert_i32_u (i32.sub (local.get $ch) (i32.const 48)))))
              )
            )
            (local.set $pos (i32.add (local.get $pos) (i32.const 1)))
            (br $num)
          )
        )
        (br $num_done)
      )
    )
    (f64.mul (local.get $sign) (local.get $val))
  )

  (func (export "res_dsp_configure") (param $ptr i32) (param $len i32) (result i32)
    (local $end i32)
    (local $pos i32)
    (local $vol f64)
    (local $bal f64)
    (local $base_gain f64)
    (local $gl f64)
    (local $gr f64)

    (local.set $end (i32.add (local.get $ptr) (local.get $len)))
    (local.set $vol (f64.const 80.0))
    (local.set $bal (f64.const 0.0))

    ;; Parse "volume":
    (local.set $pos (call $find_after (local.get $ptr) (local.get $len) (i32.const 64) (i32.const 9)))
    (if (i32.ge_s (local.get $pos) (i32.const 0))
      (then
        (local.set $vol (call $parse_f64 (local.get $pos) (local.get $end)))
      )
    )
    ;; Clamp volume 0..=100
    (if (f64.lt (local.get $vol) (f64.const 0.0)) (then (local.set $vol (f64.const 0.0))))
    (if (f64.gt (local.get $vol) (f64.const 100.0)) (then (local.set $vol (f64.const 100.0))))

    ;; Parse "balance":
    (local.set $pos (call $find_after (local.get $ptr) (local.get $len) (i32.const 96) (i32.const 10)))
    (if (i32.ge_s (local.get $pos) (i32.const 0))
      (then
        (local.set $bal (call $parse_f64 (local.get $pos) (local.get $end)))
      )
    )
    (if (f64.lt (local.get $bal) (f64.const -100.0)) (then (local.set $bal (f64.const -100.0))))
    (if (f64.gt (local.get $bal) (f64.const 100.0)) (then (local.set $bal (f64.const 100.0))))

    ;; Check "muted":true
    (if (i32.ge_s (call $find_after (local.get $ptr) (local.get $len) (i32.const 80) (i32.const 12)) (i32.const 0))
      (then
        (global.set $gain_l (f64.const 0.0))
        (global.set $gain_r (f64.const 0.0))
        (return (i32.const 0))
      )
    )

    ;; Smooth audio taper: gain = (vol / 100)^2
    (local.set $base_gain (f64.div (local.get $vol) (f64.const 100.0)))
    (local.set $base_gain (f64.mul (local.get $base_gain) (local.get $base_gain)))

    (local.set $gl (local.get $base_gain))
    (local.set $gr (local.get $base_gain))
    (if (f64.gt (local.get $bal) (f64.const 0.0))
      (then
        (local.set $gl (f64.mul (local.get $base_gain) (f64.sub (f64.const 1.0) (f64.div (local.get $bal) (f64.const 100.0)))))
      )
    )
    (if (f64.lt (local.get $bal) (f64.const 0.0))
      (then
        (local.set $gr (f64.mul (local.get $base_gain) (f64.add (f64.const 1.0) (f64.div (local.get $bal) (f64.const 100.0)))))
      )
    )

    (global.set $gain_l (local.get $gl))
    (global.set $gain_r (local.get $gr))
    (i32.const 0)
  )

  (func (export "res_dsp_reset"))

  (func (export "res_dsp_describe_stage") (param $out_ptr i32) (param $out_cap i32) (result i32)
    (local $i i32)
    (if (i32.lt_s (local.get $out_cap) (i32.const 32))
      (then (return (i32.const 0)))
    )
    (local.set $i (i32.const 0))
    (loop $cp
      (i32.store8 (i32.add (local.get $out_ptr) (local.get $i)) (i32.load8_u (local.get $i)))
      (local.set $i (i32.add (local.get $i) (i32.const 1)))
      (br_if $cp (i32.lt_s (local.get $i) (i32.const 32)))
    )
    (i32.const 32)
  )

  (func (export "res_dsp_process_f64") (param $buf i32) (param $frames i32) (param $channels i32) (param $rate i32) (result i32)
    (local $i i32)
    (local $total i32)
    (local $off i32)
    (local $ch i32)
    (local $gain f64)
    (local.set $total (i32.mul (local.get $frames) (local.get $channels)))
    (local.set $i (i32.const 0))
    (block $done
      (loop $lp
        (br_if $done (i32.ge_s (local.get $i) (local.get $total)))
        (local.set $off (i32.add (local.get $buf) (i32.shl (local.get $i) (i32.const 3))))
        (local.set $ch (i32.rem_s (local.get $i) (local.get $channels)))
        (local.set $gain
          (select (global.get $gain_l) (global.get $gain_r) (i32.eq (local.get $ch) (i32.const 0))))
        (f64.store (local.get $off) (f64.mul (f64.load (local.get $off)) (local.get $gain)))
        (local.set $i (i32.add (local.get $i) (i32.const 1)))
        (br $lp)
      )
    )
    (i32.const 0)
  )
)
