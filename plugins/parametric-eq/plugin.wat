(module
  (import "resonance" "dsp_biquad_coeffs"
    (func $host_biquad_coeffs (param i32 f64 f64 f64 f64 i32) (result i32)))
  (import "resonance" "dsp_biquad_response"
    (func $host_biquad_response (param i32 i32 f64 i32 i32 i32) (result i32)))

  (memory (export "memory") 8)

  ;; Static literals
  (data (i32.const 0)   "64-bit 10-Band Parametric Equalizer")       ;; len 35
  (data (i32.const 40)  "\"sample_rate\":")                           ;; len 14
  (data (i32.const 60)  "\"preamp_db\":")                             ;; len 12
  (data (i32.const 80)  "\"action_id\":\"")                           ;; len 13
  (data (i32.const 100) "\"input_text\":\"")                          ;; len 14
  (data (i32.const 120) "low_shelf")                                  ;; len 9
  (data (i32.const 132) "high_shelf")                                 ;; len 10
  (data (i32.const 144) "low_pass")                                   ;; len 8
  (data (i32.const 156) "high_pass")                                  ;; len 9
  (data (i32.const 168) "notch")                                      ;; len 5
  (data (i32.const 176) "peaking")                                    ;; len 7
  (data (i32.const 188) "flatten")                                    ;; len 7
  (data (i32.const 200) "auto_headroom")                              ;; len 13
  (data (i32.const 216) "import_autoeq")                              ;; len 13

  ;; JSON fragments for res_ui_evaluate / res_ui_action
  (data (i32.const 240) "{\"plots\":[{\"plot_id\":\"eq_response\",\"curves\":[") ;; len 45
  (data (i32.const 296) "{\"id\":\"combined\",\"label\":\"Combined Response\",\"color\":\"#38BDF8\",\"stroke_width\":2.6,\"dashed\":false,\"fill_opacity\":0.16,\"points\":[") ;; len 127
  (data (i32.const 432) "],\"handles\":[")                                          ;; len 13
  (data (i32.const 452) "],\"summary_badges\":[\"Preamp: ")                         ;; len 29
  (data (i32.const 488) " dB\",\"Peak: ")                                           ;; len 12
  (data (i32.const 508) " dB\"]}]}")                                                ;; len 8
  (data (i32.const 524) "{\"id\":\"b")                                              ;; len 8
  (data (i32.const 536) "\",\"label\":\"Band ")                                     ;; len 16
  (data (i32.const 556) "\",\"color\":\"")                                          ;; len 11
  (data (i32.const 572) "\",\"stroke_width\":1.2,\"dashed\":true,\"fill_opacity\":0.0,\"points\":[") ;; len 64
  (data (i32.const 640) "\",\"label\":\"")                                          ;; len 11
  (data (i32.const 656) "\",\"x\":")                                                ;; len 6
  (data (i32.const 664) ",\"y\":")                                                  ;; len 5
  (data (i32.const 672) ",\"z\":")                                                  ;; len 5
  (data (i32.const 680) ",\"enabled\":")                                            ;; len 11
  (data (i32.const 696) "{\"ok\":true,\"message\":\"")                              ;; len 22
  (data (i32.const 724) "{\"ok\":false,\"message\":\"")                             ;; len 23
  (data (i32.const 752) "\",\"settings\":{")                                        ;; len 14
  (data (i32.const 772) "Reset all 10 bands and preamp to 0.0 dB")                  ;; len 39
  (data (i32.const 816) "Auto Headroom applied: preamp set to ")                    ;; len 37
  (data (i32.const 860) "Imported AutoEQ / REW preset")                             ;; len 28
  (data (i32.const 896) "No valid AutoEQ / REW filter lines found")                 ;; len 40
  (data (i32.const 944) "Unknown action")                                           ;; len 14
  (data (i32.const 964) "Preamp:")                                                  ;; len 7
  (data (i32.const 976) "Filter")                                                   ;; len 6
  (data (i32.const 988) "Fc")                                                       ;; len 2
  (data (i32.const 992) "Gain")                                                     ;; len 4

  ;; Precomputed tables
  (data (i32.const 1024) "\00\00\00\00\00\00\40\40\00\00\00\00\00\00\50\40\00\00\00\00\00\40\5f\40\00\00\00\00\00\40\6f\40\00\00\00\00\00\40\7f\40\00\00\00\00\00\40\8f\40\00\00\00\00\00\40\9f\40\00\00\00\00\00\40\af\40\00\00\00\00\00\40\bf\40\00\00\00\00\00\40\cf\40") ;; 0x0400: f64[10]
  (data (i32.const 1152) "#F43F5E#FB7185#F97316#F59E0B#EAB308#22C55E#14B8A6#38BDF8#6366F1#A855F7")        ;; 0x0480: 10 * 7 bytes
  (data (i32.const 8192) "\00\00\00\00\00\00\34\40\12\f4\a3\e1\32\1e\35\40\28\78\cb\3f\65\4c\36\40\73\4d\9e\08\7c\8b\37\40\a1\a4\3e\f6\68\dc\38\40\64\29\e8\45\2b\40\3a\40\38\82\4b\79\d0\b7\3b\40\e8\be\b8\22\75\44\3d\40\72\60\b3\bc\45\e7\3e\40\1d\a5\c9\c6\bf\50\40\40\b4\86\ef\cb\38\3a\41\40\79\d1\0a\cc\be\30\42\40\35\eb\53\88\0c\35\43\40\66\31\76\32\e7\47\44\40\ca\8d\f2\01\1f\6a\45\40\d6\bb\db\d1\8f\9c\46\40\5d\bd\63\c7\21\e0\47\40\92\aa\b8\01\ca\35\49\40\03\17\b6\53\8b\9e\4a\40\ca\b7\f7\07\77\1b\4c\40\04\d4\e1\af\ad\ad\4d\40\4f\56\3c\fe\5f\56\4f\40\1c\0d\03\d7\67\8b\50\40\55\a9\17\3b\28\78\51\40\16\d6\79\85\24\72\52\40\44\90\cb\16\1a\7a\53\40\55\ab\a9\e5\d0\90\54\40\e1\75\27\16\1c\b7\55\40\78\14\c2\99\da\ed\56\40\97\be\44\d8\f7\35\58\40\74\cf\1d\62\6c\90\59\40\60\c3\ab\ac\3e\fe\5a\40\75\c7\10\d9\83\80\5c\40\f8\7a\23\86\60\18\5e\40\ba\ec\1b\ae\09\c7\5f\40\7d\61\52\c8\e2\c6\60\40\b3\ef\00\55\f6\b6\61\40\f4\dc\03\5c\75\b4\62\40\56\92\d4\e6\1f\c0\63\40\1f\1c\f6\ba\c0\da\64\40\3d\69\91\f3\2d\05\66\40\3a\b2\a7\a3\49\40\67\40\2a\e7\55\81\02\8d\68\40\55\e2\aa\9a\54\ec\69\40\15\5e\99\14\4a\5f\6b\40\62\54\96\f4\fb\e6\6c\40\e8\84\7c\f5\92\84\6e\40\eb\33\2b\34\a4\1c\70\40\e1\6b\dc\90\33\03\71\40\ad\20\31\3a\a6\f6\71\40\8e\1a\ee\9c\b4\f7\72\40\ee\e9\f3\74\21\07\74\40\fd\61\c4\60\ba\25\75\40\e3\18\47\7d\58\54\76\40\33\ee\42\0a\e1\93\77\40\cd\30\09\18\46\e5\78\40\78\f4\d5\3e\87\49\7a\40\e0\81\70\60\b2\c1\7b\40\ee\8f\9e\74\e4\4e\7d\40\14\28\05\61\4a\f2\7e\40\ed\5f\8d\ee\90\56\80\40\f1\9a\6b\31\5d\40\81\40\f8\03\6c\16\3b\37\82\40\35\a4\5c\a1\e5\3b\83\40\9b\4e\37\4a\22\4f\84\40\2f\77\b9\92\c1\71\85\40\74\b5\58\a4\9f\a4\86\40\d5\9a\0b\f7\a4\e8\87\40\18\36\65\01\c7\3e\89\40\07\ad\88\f2\08\a8\8a\40\de\ca\81\76\7c\25\8c\40\2c\41\97\85\42\b8\8d\40\10\aa\33\3f\8c\61\8f\40\e8\90\85\e8\4d\91\90\40\7c\49\96\b5\62\7e\91\40\f6\cc\db\20\b8\78\92\40\66\1d\7d\ce\0b\81\93\40\ed\46\62\fc\25\98\94\40\b8\06\e6\19\da\be\95\40\e5\2c\02\68\07\f6\96\40\af\10\70\a2\99\3e\98\40\26\36\3d\b2\89\99\99\40\4c\6e\5b\6a\de\07\9b\40\39\4a\bb\4e\ad\8a\9c\40\5a\b6\87\66\1b\23\9e\40\b8\00\22\1a\5e\d2\9f\40\7c\3a\c3\0e\de\cc\a0\40\33\8f\e5\33\47\bd\a1\40\f8\16\3a\9c\20\bb\a2\40\5a\fe\b1\95\2a\c7\a3\40\58\da\1b\2e\30\e2\a4\40\38\ac\f6\cc\07\0d\a6\40\b8\1c\de\d5\93\48\a7\40\96\f9\0a\54\c3\95\a8\40\df\e1\69\af\92\f5\a9\40\be\4f\d1\6b\0c\69\ab\40\6b\da\e7\f2\49\f1\ac\40\36\a3\53\69\74\8f\ae\40\bc\36\ea\c7\62\22\b0\40\34\74\79\58\44\09\b1\40\e9\9c\fc\cd\0d\fd\b1\40\a8\74\f9\d6\77\fe\b2\40\6a\76\be\74\45\0e\b4\40\86\e7\1c\8f\44\2d\b5\40\4a\e1\64\90\4e\5c\b6\40\7c\7b\19\0a\49\9c\b7\40\7a\dd\d9\62\26\ee\b8\40\13\f5\02\8e\e6\52\ba\40\70\ef\94\cd\97\cb\bb\40\08\57\ef\7e\57\59\bd\40\f4\ef\fe\f2\52\fd\be\40\4c\8b\40\29\64\5c\c0\40\78\c6\84\c7\83\46\c1\40\62\a6\c0\b0\b9\3d\c2\40\0b\95\6f\2b\c1\42\c3\40\e9\eb\f2\f5\5f\56\c4\40\14\21\5f\dc\66\79\c5\40\a0\9a\a8\56\b2\ac\c6\40\01\fc\a7\2f\2b\f1\c7\40\43\73\74\35\c7\47\c9\40\23\9f\99\f3\89\b1\ca\40\60\1e\b6\77\85\2f\cc\40\86\bb\17\21\db\c2\cd\40\b2\7b\f2\7b\bc\6c\cf\40\d2\50\6c\14\36\97\d0\40\39\7f\91\68\9f\84\d1\40\a6\5b\81\14\4e\7f\d2\40\00\00\00\00\00\88\d3\40")    ;; 0x2000: f64[128]

  (global $heap (mut i32) (i32.const 163840))       ;; 0x28000
  (global $sample_rate (mut f64) (f64.const 48000.0))
  (global $preamp_db (mut f64) (f64.const 0.0))
  (global $preamp_lin (mut f64) (f64.const 1.0))
  (global $out_pos (mut i32) (i32.const 12288))     ;; 0x3000

  (func (export "res_api_version") (result i32)
    i32.const 1
  )

  (func (export "res_alloc") (param $len i32) (result i32)
    (local $ptr i32)
    (local $end i32)
    (local $needed i32)
    (local $cur i32)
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

  (func (export "res_dsp_describe_stage") (param $out_ptr i32) (param $out_cap i32) (result i32)
    (local $n i32)
    (local $i i32)
    (local.set $n (i32.const 35))
    (if (i32.gt_s (local.get $n) (local.get $out_cap))
      (then (local.set $n (local.get $out_cap)))
    )
    (local.set $i (i32.const 0))
    (block $done
      (loop $cp
        (br_if $done (i32.ge_s (local.get $i) (local.get $n)))
        (i32.store8 (i32.add (local.get $out_ptr) (local.get $i)) (i32.load8_u (local.get $i)))
        (local.set $i (i32.add (local.get $i) (i32.const 1)))
        (br $cp)
      )
    )
    (local.get $n)
  )

  ;; Fast accurate 10^(db/20) using 2^(u) = 2^n * exp(frac * ln2)
  (func $db_to_lin (param $db f64) (result f64)
    (local $u f64)
    (local $n i32)
    (local $f f64)
    (local $t f64)
    (local $term f64)
    (local $sum f64)
    (local $k i32)
    (local $scale f64)
    ;; u = (db / 20.0) * log2(10) = db * 0.16609640474436812
    (local.set $u (f64.mul (local.get $db) (f64.const 0.16609640474436812)))
    (local.set $n (i32.trunc_f64_s (f64.floor (local.get $u))))
    (local.set $f (f64.sub (local.get $u) (f64.convert_i32_s (local.get $n))))
    ;; t = f * ln(2) in [0, 0.69315)
    (local.set $t (f64.mul (local.get $f) (f64.const 0.6931471805599453)))
    (local.set $sum (f64.const 1.0))
    (local.set $term (f64.const 1.0))
    (local.set $k (i32.const 1))
    (block $tdone
      (loop $tloop
        (br_if $tdone (i32.gt_s (local.get $k) (i32.const 10)))
        (local.set $term (f64.div (f64.mul (local.get $term) (local.get $t)) (f64.convert_i32_s (local.get $k))))
        (local.set $sum (f64.add (local.get $sum) (local.get $term)))
        (local.set $k (i32.add (local.get $k) (i32.const 1)))
        (br $tloop)
      )
    )
    (local.set $scale (f64.const 1.0))
    (if (i32.gt_s (local.get $n) (i32.const 0))
      (then
        (block $pdone
          (loop $ploop
            (br_if $pdone (i32.le_s (local.get $n) (i32.const 0)))
            (local.set $scale (f64.mul (local.get $scale) (f64.const 2.0)))
            (local.set $n (i32.sub (local.get $n) (i32.const 1)))
            (br $ploop)
          )
        )
      )
      (else
        (block $ndone
          (loop $nloop
            (br_if $ndone (i32.ge_s (local.get $n) (i32.const 0)))
            (local.set $scale (f64.mul (local.get $scale) (f64.const 0.5)))
            (local.set $n (i32.add (local.get $n) (i32.const 1)))
            (br $nloop)
          )
        )
      )
    )
    (f64.mul (local.get $sum) (local.get $scale))
  )

  ;; Helper: find needle inside haystack, return offset right after needle or -1
  (func $find_after (param $h_ptr i32) (param $h_len i32) (param $n_ptr i32) (param $n_len i32) (result i32)
    (local $i i32)
    (local $j i32)
    (local $limit i32)
    (local $ok i32)
    (if (i32.lt_s (local.get $h_len) (local.get $n_len))
      (then (return (i32.const -1)))
    )
    (local.set $limit (i32.sub (local.get $h_len) (local.get $n_len)))
    (local.set $i (i32.const 0))
    (block $done
      (loop $outer
        (br_if $done (i32.gt_s (local.get $i) (local.get $limit)))
        (local.set $j (i32.const 0))
        (local.set $ok (i32.const 1))
        (block $in_done
          (loop $inner
            (br_if $in_done (i32.ge_s (local.get $j) (local.get $n_len)))
            (if (i32.ne
                  (i32.load8_u (i32.add (local.get $h_ptr) (i32.add (local.get $i) (local.get $j))))
                  (i32.load8_u (i32.add (local.get $n_ptr) (local.get $j))))
              (then
                (local.set $ok (i32.const 0))
                (br $in_done)
              )
            )
            (local.set $j (i32.add (local.get $j) (i32.const 1)))
            (br $inner)
          )
        )
        (if (local.get $ok)
          (then (return (i32.add (local.get $h_ptr) (i32.add (local.get $i) (local.get $n_len)))))
        )
        (local.set $i (i32.add (local.get $i) (i32.const 1)))
        (br $outer)
      )
    )
    (i32.const -1)
  )

  ;; Helper: check prefix match at $pos against static string ($s_ptr, $s_len)
  (func $starts_with (param $pos i32) (param $end i32) (param $s_ptr i32) (param $s_len i32) (result i32)
    (local $i i32)
    (if (i32.lt_s (i32.sub (local.get $end) (local.get $pos)) (local.get $s_len))
      (then (return (i32.const 0)))
    )
    (local.set $i (i32.const 0))
    (block $done
      (loop $lp
        (br_if $done (i32.ge_s (local.get $i) (local.get $s_len)))
        (if (i32.ne
              (i32.load8_u (i32.add (local.get $pos) (local.get $i)))
              (i32.load8_u (i32.add (local.get $s_ptr) (local.get $i))))
          (then (return (i32.const 0)))
        )
        (local.set $i (i32.add (local.get $i) (i32.const 1)))
        (br $lp)
      )
    )
    (i32.const 1)
  )

  ;; Skip spaces/tabs
  (func $skip_ws (param $pos i32) (param $end i32) (result i32)
    (local $ch i32)
    (block $done
      (loop $lp
        (br_if $done (i32.ge_s (local.get $pos) (local.get $end)))
        (local.set $ch (i32.load8_u (local.get $pos)))
        (if (i32.or (i32.eq (local.get $ch) (i32.const 32)) (i32.eq (local.get $ch) (i32.const 9)))
          (then
            (local.set $pos (i32.add (local.get $pos) (i32.const 1)))
            (br $lp)
          )
        )
        (br $done)
      )
    )
    (local.get $pos)
  )

  ;; Parse signed decimal f64 starting at $pos
  (func $parse_f64 (param $pos i32) (param $end i32) (result f64)
    (local $sign f64)
    (local $val f64)
    (local $frac f64)
    (local $in_frac i32)
    (local $ch i32)
    (local.set $pos (call $skip_ws (local.get $pos) (local.get $end)))
    (local.set $sign (f64.const 1.0))
    (local.set $val (f64.const 0.0))
    (local.set $frac (f64.const 0.1))
    (local.set $in_frac (i32.const 0))
    (if (i32.lt_s (local.get $pos) (local.get $end))
      (then
        (local.set $ch (i32.load8_u (local.get $pos)))
        (if (i32.eq (local.get $ch) (i32.const 45)) ;; '-'
          (then
            (local.set $sign (f64.const -1.0))
            (local.set $pos (i32.add (local.get $pos) (i32.const 1)))
          )
          (else
            (if (i32.eq (local.get $ch) (i32.const 43)) ;; '+'
              (then (local.set $pos (i32.add (local.get $pos) (i32.const 1))))
            )
          )
        )
      )
    )
    (block $done
      (loop $lp
        (br_if $done (i32.ge_s (local.get $pos) (local.get $end)))
        (local.set $ch (i32.load8_u (local.get $pos)))
        (if (i32.eq (local.get $ch) (i32.const 46)) ;; '.'
          (then
            (local.set $in_frac (i32.const 1))
            (local.set $pos (i32.add (local.get $pos) (i32.const 1)))
            (br $lp)
          )
        )
        (if (i32.and (i32.ge_s (local.get $ch) (i32.const 48)) (i32.le_s (local.get $ch) (i32.const 57)))
          (then
            (if (local.get $in_frac)
              (then
                (local.set $val (f64.add (local.get $val) (f64.mul (f64.convert_i32_s (i32.sub (local.get $ch) (i32.const 48))) (local.get $frac))))
                (local.set $frac (f64.mul (local.get $frac) (f64.const 0.1)))
              )
              (else
                (local.set $val (f64.add (f64.mul (local.get $val) (f64.const 10.0)) (f64.convert_i32_s (i32.sub (local.get $ch) (i32.const 48)))))
              )
            )
            (local.set $pos (i32.add (local.get $pos) (i32.const 1)))
            (br $lp)
          )
        )
        (br $done)
      )
    )
    (f64.mul (local.get $sign) (local.get $val))
  )

  ;; Build dynamic JSON key needle `"b<n>_<suffix>":` at scratch address 0x0380 (896 -> wait use 1000..1020)
  ;; Actually 0x03E8 (1000) has 24 bytes free before 1024! Let's use 1000..1023.
  ;; Suffix code: 0=enabled, 1=type, 2=freq, 3=gain, 4=q. Returns needle length.
  (func $build_band_key (param $band_idx i32) (param $suffix i32) (result i32)
    (local $p i32)
    (local $n i32)
    (local.set $p (i32.const 1000))
    (i32.store8 (local.get $p) (i32.const 34)) ;; '"'
    (local.set $p (i32.add (local.get $p) (i32.const 1)))
    (i32.store8 (local.get $p) (i32.const 98)) ;; 'b'
    (local.set $p (i32.add (local.get $p) (i32.const 1)))
    (local.set $n (i32.add (local.get $band_idx) (i32.const 1)))
    (if (i32.ge_s (local.get $n) (i32.const 10))
      (then
        (i32.store8 (local.get $p) (i32.const 49)) ;; '1'
        (local.set $p (i32.add (local.get $p) (i32.const 1)))
        (i32.store8 (local.get $p) (i32.const 48)) ;; '0'
        (local.set $p (i32.add (local.get $p) (i32.const 1)))
      )
      (else
        (i32.store8 (local.get $p) (i32.add (i32.const 48) (local.get $n)))
        (local.set $p (i32.add (local.get $p) (i32.const 1)))
      )
    )
    (i32.store8 (local.get $p) (i32.const 95)) ;; '_'
    (local.set $p (i32.add (local.get $p) (i32.const 1)))
    (if (i32.eq (local.get $suffix) (i32.const 0))
      (then ;; enabled
        (i32.store8 (local.get $p) (i32.const 101)) (local.set $p (i32.add (local.get $p) (i32.const 1)))
        (i32.store8 (local.get $p) (i32.const 110)) (local.set $p (i32.add (local.get $p) (i32.const 1)))
        (i32.store8 (local.get $p) (i32.const 97))  (local.set $p (i32.add (local.get $p) (i32.const 1)))
        (i32.store8 (local.get $p) (i32.const 98))  (local.set $p (i32.add (local.get $p) (i32.const 1)))
        (i32.store8 (local.get $p) (i32.const 108)) (local.set $p (i32.add (local.get $p) (i32.const 1)))
        (i32.store8 (local.get $p) (i32.const 101)) (local.set $p (i32.add (local.get $p) (i32.const 1)))
        (i32.store8 (local.get $p) (i32.const 100)) (local.set $p (i32.add (local.get $p) (i32.const 1)))
      )
    )
    (if (i32.eq (local.get $suffix) (i32.const 1))
      (then ;; type
        (i32.store8 (local.get $p) (i32.const 116)) (local.set $p (i32.add (local.get $p) (i32.const 1)))
        (i32.store8 (local.get $p) (i32.const 121)) (local.set $p (i32.add (local.get $p) (i32.const 1)))
        (i32.store8 (local.get $p) (i32.const 112)) (local.set $p (i32.add (local.get $p) (i32.const 1)))
        (i32.store8 (local.get $p) (i32.const 101)) (local.set $p (i32.add (local.get $p) (i32.const 1)))
      )
    )
    (if (i32.eq (local.get $suffix) (i32.const 2))
      (then ;; freq
        (i32.store8 (local.get $p) (i32.const 102)) (local.set $p (i32.add (local.get $p) (i32.const 1)))
        (i32.store8 (local.get $p) (i32.const 114)) (local.set $p (i32.add (local.get $p) (i32.const 1)))
        (i32.store8 (local.get $p) (i32.const 101)) (local.set $p (i32.add (local.get $p) (i32.const 1)))
        (i32.store8 (local.get $p) (i32.const 113)) (local.set $p (i32.add (local.get $p) (i32.const 1)))
      )
    )
    (if (i32.eq (local.get $suffix) (i32.const 3))
      (then ;; gain
        (i32.store8 (local.get $p) (i32.const 103)) (local.set $p (i32.add (local.get $p) (i32.const 1)))
        (i32.store8 (local.get $p) (i32.const 97))  (local.set $p (i32.add (local.get $p) (i32.const 1)))
        (i32.store8 (local.get $p) (i32.const 105)) (local.set $p (i32.add (local.get $p) (i32.const 1)))
        (i32.store8 (local.get $p) (i32.const 110)) (local.set $p (i32.add (local.get $p) (i32.const 1)))
      )
    )
    (if (i32.eq (local.get $suffix) (i32.const 4))
      (then ;; q
        (i32.store8 (local.get $p) (i32.const 113)) (local.set $p (i32.add (local.get $p) (i32.const 1)))
      )
    )
    (i32.store8 (local.get $p) (i32.const 34)) ;; '"'
    (local.set $p (i32.add (local.get $p) (i32.const 1)))
    (i32.store8 (local.get $p) (i32.const 58)) ;; ':'
    (local.set $p (i32.add (local.get $p) (i32.const 1)))
    (i32.sub (local.get $p) (i32.const 1000))
  )

  ;; Reset all 10 band parameters to defaults at 0x0500 (1280)
  (func $init_default_bands
    (local $i i32)
    (local $base i32)
    (global.set $preamp_db (f64.const 0.0))
    (local.set $i (i32.const 0))
    (block $done
      (loop $lp
        (br_if $done (i32.ge_s (local.get $i) (i32.const 10)))
        (local.set $base (i32.add (i32.const 1280) (i32.mul (local.get $i) (i32.const 40))))
        (i32.store (local.get $base) (i32.const 1)) ;; enabled = true
        (i32.store (i32.add (local.get $base) (i32.const 4)) (i32.const 0)) ;; kind = peaking
        (f64.store (i32.add (local.get $base) (i32.const 8))
          (f64.load (i32.add (i32.const 1024) (i32.mul (local.get $i) (i32.const 8)))))
        (f64.store (i32.add (local.get $base) (i32.const 16)) (f64.const 0.0))
        (f64.store (i32.add (local.get $base) (i32.const 24)) (f64.const 1.41))
        (local.set $i (i32.add (local.get $i) (i32.const 1)))
        (br $lp)
      )
    )
  )

  ;; Parse sample_rate, preamp_db, and all 10 bands from a JSON payload ($ptr, $len)
  (func $parse_config_json (param $ptr i32) (param $len i32)
    (local $end i32)
    (local $pos i32)
    (local $i i32)
    (local $klen i32)
    (local $base i32)
    (local $ch i32)
    (local $sr f64)
    (local.set $end (i32.add (local.get $ptr) (local.get $len)))
    (call $init_default_bands)

    ;; sample_rate
    (local.set $pos (call $find_after (local.get $ptr) (local.get $len) (i32.const 40) (i32.const 14)))
    (if (i32.ge_s (local.get $pos) (i32.const 0))
      (then
        (local.set $sr (call $parse_f64 (local.get $pos) (local.get $end)))
        (if (i32.and (f64.ge (local.get $sr) (f64.const 8000.0)) (f64.le (local.get $sr) (f64.const 768000.0)))
          (then (global.set $sample_rate (local.get $sr)))
        )
      )
    )

    ;; preamp_db
    (local.set $pos (call $find_after (local.get $ptr) (local.get $len) (i32.const 60) (i32.const 12)))
    (if (i32.ge_s (local.get $pos) (i32.const 0))
      (then
        (global.set $preamp_db
          (f64.max (f64.const -24.0) (f64.min (f64.const 12.0) (call $parse_f64 (local.get $pos) (local.get $end)))))
      )
    )

    ;; 10 bands
    (local.set $i (i32.const 0))
    (block $bdone
      (loop $blp
        (br_if $bdone (i32.ge_s (local.get $i) (i32.const 10)))
        (local.set $base (i32.add (i32.const 1280) (i32.mul (local.get $i) (i32.const 40))))

        ;; enabled
        (local.set $klen (call $build_band_key (local.get $i) (i32.const 0)))
        (local.set $pos (call $find_after (local.get $ptr) (local.get $len) (i32.const 1000) (local.get $klen)))
        (if (i32.ge_s (local.get $pos) (i32.const 0))
          (then
            (local.set $pos (call $skip_ws (local.get $pos) (local.get $end)))
            (if (i32.lt_s (local.get $pos) (local.get $end))
              (then
                (local.set $ch (i32.load8_u (local.get $pos)))
                (i32.store (local.get $base) (i32.eq (local.get $ch) (i32.const 116))) ;; 't' -> true
              )
            )
          )
        )

        ;; type
        (local.set $klen (call $build_band_key (local.get $i) (i32.const 1)))
        (local.set $pos (call $find_after (local.get $ptr) (local.get $len) (i32.const 1000) (local.get $klen)))
        (if (i32.ge_s (local.get $pos) (i32.const 0))
          (then
            (local.set $pos (call $skip_ws (local.get $pos) (local.get $end)))
            (if (i32.and (i32.lt_s (local.get $pos) (local.get $end)) (i32.eq (i32.load8_u (local.get $pos)) (i32.const 34)))
              (then (local.set $pos (i32.add (local.get $pos) (i32.const 1))))
            )
            (if (call $starts_with (local.get $pos) (local.get $end) (i32.const 120) (i32.const 9))
              (then (i32.store (i32.add (local.get $base) (i32.const 4)) (i32.const 1)))
              (else
                (if (call $starts_with (local.get $pos) (local.get $end) (i32.const 132) (i32.const 10))
                  (then (i32.store (i32.add (local.get $base) (i32.const 4)) (i32.const 2)))
                  (else
                    (if (call $starts_with (local.get $pos) (local.get $end) (i32.const 144) (i32.const 8))
                      (then (i32.store (i32.add (local.get $base) (i32.const 4)) (i32.const 3)))
                      (else
                        (if (call $starts_with (local.get $pos) (local.get $end) (i32.const 156) (i32.const 9))
                          (then (i32.store (i32.add (local.get $base) (i32.const 4)) (i32.const 4)))
                          (else
                            (if (call $starts_with (local.get $pos) (local.get $end) (i32.const 168) (i32.const 5))
                              (then (i32.store (i32.add (local.get $base) (i32.const 4)) (i32.const 5)))
                              (else (i32.store (i32.add (local.get $base) (i32.const 4)) (i32.const 0)))
                            )
                          )
                        )
                      )
                    )
                  )
                )
              )
            )
          )
        )

        ;; freq
        (local.set $klen (call $build_band_key (local.get $i) (i32.const 2)))
        (local.set $pos (call $find_after (local.get $ptr) (local.get $len) (i32.const 1000) (local.get $klen)))
        (if (i32.ge_s (local.get $pos) (i32.const 0))
          (then
            (f64.store (i32.add (local.get $base) (i32.const 8))
              (f64.max (f64.const 20.0) (f64.min (f64.const 20000.0) (call $parse_f64 (local.get $pos) (local.get $end)))))
          )
        )

        ;; gain
        (local.set $klen (call $build_band_key (local.get $i) (i32.const 3)))
        (local.set $pos (call $find_after (local.get $ptr) (local.get $len) (i32.const 1000) (local.get $klen)))
        (if (i32.ge_s (local.get $pos) (i32.const 0))
          (then
            (f64.store (i32.add (local.get $base) (i32.const 16))
              (f64.max (f64.const -18.0) (f64.min (f64.const 18.0) (call $parse_f64 (local.get $pos) (local.get $end)))))
          )
        )

        ;; q
        (local.set $klen (call $build_band_key (local.get $i) (i32.const 4)))
        (local.set $pos (call $find_after (local.get $ptr) (local.get $len) (i32.const 1000) (local.get $klen)))
        (if (i32.ge_s (local.get $pos) (i32.const 0))
          (then
            (f64.store (i32.add (local.get $base) (i32.const 24))
              (f64.max (f64.const 0.2) (f64.min (f64.const 12.0) (call $parse_f64 (local.get $pos) (local.get $end)))))
          )
        )

        (local.set $i (i32.add (local.get $i) (i32.const 1)))
        (br $blp)
      )
    )
  )

  ;; Design all 10 biquad sections at 0x0800 (2048) and pack active ones at 0x2800 (10240).
  ;; Returns count of active biquad sections packed at 0x2800.
  (func $design_all_biquads (result i32)
    (local $i i32)
    (local $pbase i32)
    (local $cbase i32)
    (local $pack_cnt i32)
    (local $pack_dst i32)
    (local $enabled i32)
    (local $kind i32)
    (local $freq f64)
    (local $gain f64)
    (local $q f64)
    (local $k i32)
    (global.set $preamp_lin (call $db_to_lin (global.get $preamp_db)))
    (local.set $pack_cnt (i32.const 0))
    (local.set $i (i32.const 0))
    (block $done
      (loop $lp
        (br_if $done (i32.ge_s (local.get $i) (i32.const 10)))
        (local.set $pbase (i32.add (i32.const 1280) (i32.mul (local.get $i) (i32.const 40))))
        (local.set $cbase (i32.add (i32.const 2048) (i32.mul (local.get $i) (i32.const 40))))
        (local.set $enabled (i32.load (local.get $pbase)))
        (local.set $kind (i32.load (i32.add (local.get $pbase) (i32.const 4))))
        (local.set $freq (f64.load (i32.add (local.get $pbase) (i32.const 8))))
        (local.set $gain (f64.load (i32.add (local.get $pbase) (i32.const 16))))
        (local.set $q (f64.load (i32.add (local.get $pbase) (i32.const 24))))

        (if (local.get $enabled)
          (then
            (drop (call $host_biquad_coeffs
              (local.get $kind)
              (global.get $sample_rate)
              (local.get $freq)
              (local.get $gain)
              (local.get $q)
              (local.get $cbase)))
            (local.set $pack_dst (i32.add (i32.const 10240) (i32.mul (local.get $pack_cnt) (i32.const 40))))
            (local.set $k (i32.const 0))
            (block $cpdone
              (loop $cp
                (br_if $cpdone (i32.ge_s (local.get $k) (i32.const 5)))
                (f64.store (i32.add (local.get $pack_dst) (i32.mul (local.get $k) (i32.const 8)))
                  (f64.load (i32.add (local.get $cbase) (i32.mul (local.get $k) (i32.const 8)))))
                (local.set $k (i32.add (local.get $k) (i32.const 1)))
                (br $cp)
              )
            )
            (local.set $pack_cnt (i32.add (local.get $pack_cnt) (i32.const 1)))
          )
          (else
            ;; Unity bypass biquad [1, 0, 0, 0, 0]
            (f64.store (local.get $cbase) (f64.const 1.0))
            (f64.store (i32.add (local.get $cbase) (i32.const 8)) (f64.const 0.0))
            (f64.store (i32.add (local.get $cbase) (i32.const 16)) (f64.const 0.0))
            (f64.store (i32.add (local.get $cbase) (i32.const 24)) (f64.const 0.0))
            (f64.store (i32.add (local.get $cbase) (i32.const 32)) (f64.const 0.0))
          )
        )
        (local.set $i (i32.add (local.get $i) (i32.const 1)))
        (br $lp)
      )
    )
    (local.get $pack_cnt)
  )

  (func (export "res_dsp_reset")
    (local $p i32)
    (local.set $p (i32.const 3072)) ;; 0x0C00
    (block $done
      (loop $lp
        (br_if $done (i32.ge_s (local.get $p) (i32.const 4352)))
        (f64.store (local.get $p) (f64.const 0.0))
        (local.set $p (i32.add (local.get $p) (i32.const 8)))
        (br $lp)
      )
    )
  )

  (func (export "res_dsp_configure") (param $ptr i32) (param $len i32) (result i32)
    (call $parse_config_json (local.get $ptr) (local.get $len))
    (drop (call $design_all_biquads))
    (i32.const 0)
  )

  ;; Real-time 64-bit Direct Form II Transposed 10-band cascade across up to 8 channels
  (func (export "res_dsp_process_f64")
    (param $buf_ptr i32) (param $frames i32) (param $channels i32) (param $rate i32) (result i32)
    (local $f i32)
    (local $ch i32)
    (local $b i32)
    (local $idx i32)
    (local $addr i32)
    (local $x f64)
    (local $y f64)
    (local $cbase i32)
    (local $sbase i32)
    (local $b0 f64)
    (local $b1 f64)
    (local $b2 f64)
    (local $a1 f64)
    (local $a2 f64)
    (local $z1 f64)
    (local $z2 f64)
    (local $pre f64)
    (local $max_ch i32)

    ;; Re-design if sample rate changed dynamically
    (if (f64.ne (f64.convert_i32_s (local.get $rate)) (global.get $sample_rate))
      (then
        (if (i32.ge_s (local.get $rate) (i32.const 8000))
          (then
            (global.set $sample_rate (f64.convert_i32_s (local.get $rate)))
            (drop (call $design_all_biquads))
          )
        )
      )
    )

    (local.set $pre (global.get $preamp_lin))
    (local.set $max_ch (local.get $channels))
    (if (i32.gt_s (local.get $max_ch) (i32.const 8))
      (then (local.set $max_ch (i32.const 8)))
    )

    (local.set $f (i32.const 0))
    (block $fdone
      (loop $flp
        (br_if $fdone (i32.ge_s (local.get $f) (local.get $frames)))
        (local.set $ch (i32.const 0))
        (block $cdone
          (loop $clp
            (br_if $cdone (i32.ge_s (local.get $ch) (local.get $max_ch)))
            (local.set $idx (i32.add (i32.mul (local.get $f) (local.get $channels)) (local.get $ch)))
            (local.set $addr (i32.add (local.get $buf_ptr) (i32.mul (local.get $idx) (i32.const 8))))
            (local.set $x (f64.mul (f64.load (local.get $addr)) (local.get $pre)))

            (local.set $b (i32.const 0))
            (block $bdone
              (loop $blp
                (br_if $bdone (i32.ge_s (local.get $b) (i32.const 10)))
                ;; Skip disabled bands cleanly
                (if (i32.load (i32.add (i32.const 1280) (i32.mul (local.get $b) (i32.const 40))))
                  (then
                    (local.set $cbase (i32.add (i32.const 2048) (i32.mul (local.get $b) (i32.const 40))))
                    (local.set $sbase (i32.add (i32.const 3072) (i32.mul (i32.add (i32.mul (local.get $b) (i32.const 8)) (local.get $ch)) (i32.const 16))))
                    (local.set $b0 (f64.load (local.get $cbase)))
                    (local.set $b1 (f64.load (i32.add (local.get $cbase) (i32.const 8))))
                    (local.set $b2 (f64.load (i32.add (local.get $cbase) (i32.const 16))))
                    (local.set $a1 (f64.load (i32.add (local.get $cbase) (i32.const 24))))
                    (local.set $a2 (f64.load (i32.add (local.get $cbase) (i32.const 32))))
                    (local.set $z1 (f64.load (local.get $sbase)))
                    (local.set $z2 (f64.load (i32.add (local.get $sbase) (i32.const 8))))

                    (local.set $y (f64.add (f64.mul (local.get $b0) (local.get $x)) (local.get $z1)))
                    (local.set $z1 (f64.add (f64.sub (f64.mul (local.get $b1) (local.get $x)) (f64.mul (local.get $a1) (local.get $y))) (local.get $z2)))
                    (local.set $z2 (f64.sub (f64.mul (local.get $b2) (local.get $x)) (f64.mul (local.get $a2) (local.get $y))))

                    (f64.store (local.get $sbase) (local.get $z1))
                    (f64.store (i32.add (local.get $sbase) (i32.const 8)) (local.get $z2))
                    (local.set $x (local.get $y))
                  )
                )
                (local.set $b (i32.add (local.get $b) (i32.const 1)))
                (br $blp)
              )
            )

            (f64.store (local.get $addr) (local.get $x))
            (local.set $ch (i32.add (local.get $ch) (i32.const 1)))
            (br $clp)
          )
        )
        (local.set $f (i32.add (local.get $f) (i32.const 1)))
        (br $flp)
      )
    )
    (i32.const 0)
  )

  ;; ---------------- JSON Output Buffer Writer Helpers (base = 0x3000 = 12288) ----------------

  (func $out_reset
    (global.set $out_pos (i32.const 12288))
  )

  (func $emit_byte (param $b i32)
    (if (i32.lt_s (global.get $out_pos) (i32.const 140000))
      (then
        (i32.store8 (global.get $out_pos) (local.get $b))
        (global.set $out_pos (i32.add (global.get $out_pos) (i32.const 1)))
      )
    )
  )

  (func $emit_str (param $ptr i32) (param $len i32)
    (local $i i32)
    (local.set $i (i32.const 0))
    (block $done
      (loop $lp
        (br_if $done (i32.ge_s (local.get $i) (local.get $len)))
        (call $emit_byte (i32.load8_u (i32.add (local.get $ptr) (local.get $i))))
        (local.set $i (i32.add (local.get $i) (i32.const 1)))
        (br $lp)
      )
    )
  )

  ;; Emit non-negative integer (0..999999)
  (func $emit_u32 (param $v i32)
    (local $div i32)
    (local $started i32)
    (local $d i32)
    (if (i32.eq (local.get $v) (i32.const 0))
      (then
        (call $emit_byte (i32.const 48))
        (return)
      )
    )
    (local.set $div (i32.const 100000))
    (local.set $started (i32.const 0))
    (block $done
      (loop $lp
        (br_if $done (i32.le_s (local.get $div) (i32.const 0)))
        (local.set $d (i32.div_s (local.get $v) (local.get $div)))
        (local.set $v (i32.rem_s (local.get $v) (local.get $div)))
        (if (i32.or (local.get $started) (i32.gt_s (local.get $d) (i32.const 0)))
          (then
            (local.set $started (i32.const 1))
            (call $emit_byte (i32.add (i32.const 48) (local.get $d)))
          )
        )
        (local.set $div (i32.div_s (local.get $div) (i32.const 10)))
        (br $lp)
      )
    )
  )

  ;; Emit f64 rounded to 2 decimal places (e.g. -12.34 or 1000.00)
  (func $emit_f64_2 (param $x f64)
    (local $scaled i32)
    (local $int_part i32)
    (local $frac_part i32)
    (if (f64.lt (local.get $x) (f64.const -99999.0))
      (then (local.set $x (f64.const -99999.0)))
    )
    (if (f64.gt (local.get $x) (f64.const 99999.0))
      (then (local.set $x (f64.const 99999.0)))
    )
    (local.set $scaled (i32.trunc_f64_s (f64.nearest (f64.mul (local.get $x) (f64.const 100.0)))))
    (if (i32.lt_s (local.get $scaled) (i32.const 0))
      (then
        (call $emit_byte (i32.const 45)) ;; '-'
        (local.set $scaled (i32.sub (i32.const 0) (local.get $scaled)))
      )
    )
    (local.set $int_part (i32.div_s (local.get $scaled) (i32.const 100)))
    (local.set $frac_part (i32.rem_s (local.get $scaled) (i32.const 100)))
    (call $emit_u32 (local.get $int_part))
    (call $emit_byte (i32.const 46)) ;; '.'
    (call $emit_byte (i32.add (i32.const 48) (i32.div_s (local.get $frac_part) (i32.const 10))))
    (call $emit_byte (i32.add (i32.const 48) (i32.rem_s (local.get $frac_part) (i32.const 10))))
  )

  (func $emit_bool (param $b i32)
    (if (local.get $b)
      (then
        (call $emit_byte (i32.const 116)) (call $emit_byte (i32.const 114))
        (call $emit_byte (i32.const 117)) (call $emit_byte (i32.const 101))
      )
      (else
        (call $emit_byte (i32.const 102)) (call $emit_byte (i32.const 97))
        (call $emit_byte (i32.const 108)) (call $emit_byte (i32.const 115))
        (call $emit_byte (i32.const 101))
      )
    )
  )

  (func $emit_band_type_str (param $kind i32)
    (call $emit_byte (i32.const 34))
    (if (i32.eq (local.get $kind) (i32.const 1))
      (then (call $emit_str (i32.const 120) (i32.const 9)))
      (else
        (if (i32.eq (local.get $kind) (i32.const 2))
          (then (call $emit_str (i32.const 132) (i32.const 10)))
          (else
            (if (i32.eq (local.get $kind) (i32.const 3))
              (then (call $emit_str (i32.const 144) (i32.const 8)))
              (else
                (if (i32.eq (local.get $kind) (i32.const 4))
                  (then (call $emit_str (i32.const 156) (i32.const 9)))
                  (else
                    (if (i32.eq (local.get $kind) (i32.const 5))
                      (then (call $emit_str (i32.const 168) (i32.const 5)))
                      (else (call $emit_str (i32.const 176) (i32.const 7)))
                    )
                  )
                )
              )
            )
          )
        )
      )
    )
    (call $emit_byte (i32.const 34))
  )

  (func $pack_out (result i64)
    (local $len i32)
    (local.set $len (i32.sub (global.get $out_pos) (i32.const 12288)))
    (i64.or
      (i64.shl (i64.const 12288) (i64.const 32))
      (i64.extend_i32_u (local.get $len)))
  )

  ;; ---------------- res_ui_evaluate ----------------
  (func (export "res_ui_evaluate") (param $req_ptr i32) (param $req_len i32) (result i64)
    (local $pack_cnt i32)
    (local $i i32)
    (local $k i32)
    (local $pbase i32)
    (local $cbase i32)
    (local $enabled i32)
    (local $kind i32)
    (local $gain f64)
    (local $db f64)
    (local $peak_db f64)
    (local $first_curve i32)

    (call $parse_config_json (local.get $req_ptr) (local.get $req_len))
    (local.set $pack_cnt (call $design_all_biquads))

    (call $out_reset)
    (call $emit_str (i32.const 240) (i32.const 45)) ;; {"plots":[{"plot_id":"eq_response","curves":[

    (local.set $first_curve (i32.const 1))

    ;; Per-band individual subtle dashed curves (only for enabled bands with active shaping)
    (local.set $i (i32.const 0))
    (block $bdone
      (loop $blp
        (br_if $bdone (i32.ge_s (local.get $i) (i32.const 10)))
        (local.set $pbase (i32.add (i32.const 1280) (i32.mul (local.get $i) (i32.const 40))))
        (local.set $cbase (i32.add (i32.const 2048) (i32.mul (local.get $i) (i32.const 40))))
        (local.set $enabled (i32.load (local.get $pbase)))
        (local.set $kind (i32.load (i32.add (local.get $pbase) (i32.const 4))))
        (local.set $gain (f64.load (i32.add (local.get $pbase) (i32.const 16))))

        (if (i32.and (local.get $enabled)
              (i32.or (f64.gt (f64.abs (local.get $gain)) (f64.const 0.01))
                      (i32.ge_s (local.get $kind) (i32.const 3))))
          (then
            (drop (call $host_biquad_response
              (local.get $cbase)
              (i32.const 1)
              (global.get $sample_rate)
              (i32.const 8192)
              (i32.const 9216)
              (i32.const 128)))
            (if (i32.eqz (local.get $first_curve))
              (then (call $emit_byte (i32.const 44))) ;; ','
            )
            (local.set $first_curve (i32.const 0))
            (call $emit_str (i32.const 524) (i32.const 8)) ;; {"id":"b
            (call $emit_u32 (i32.add (local.get $i) (i32.const 1)))
            (call $emit_str (i32.const 536) (i32.const 16)) ;; ","label":"Band 
            (call $emit_u32 (i32.add (local.get $i) (i32.const 1)))
            (call $emit_str (i32.const 556) (i32.const 11)) ;; ","color":"
            (call $emit_str (i32.add (i32.const 1152) (i32.mul (local.get $i) (i32.const 7))) (i32.const 7))
            (call $emit_str (i32.const 572) (i32.const 64)) ;; ","stroke_width":1.2,"dashed":true,"fill_opacity":0.0,"points":[
            (local.set $k (i32.const 0))
            (block $pdone
              (loop $plp
                (br_if $pdone (i32.ge_s (local.get $k) (i32.const 128)))
                (if (i32.gt_s (local.get $k) (i32.const 0))
                  (then (call $emit_byte (i32.const 44)))
                )
                (call $emit_byte (i32.const 91)) ;; '['
                (call $emit_f64_2 (f64.load (i32.add (i32.const 8192) (i32.mul (local.get $k) (i32.const 8)))))
                (call $emit_byte (i32.const 44))
                (call $emit_f64_2 (f64.load (i32.add (i32.const 9216) (i32.mul (local.get $k) (i32.const 8)))))
                (call $emit_byte (i32.const 93)) ;; ']'
                (local.set $k (i32.add (local.get $k) (i32.const 2)))
                (br $plp)
              )
            )
            (call $emit_byte (i32.const 93))  ;; ']'
            (call $emit_byte (i32.const 125)) ;; '}'
          )
        )

        (local.set $i (i32.add (local.get $i) (i32.const 1)))
        (br $blp)
      )
    )

    ;; Combined total curve (128 points including preamp_db)
    (drop (call $host_biquad_response
      (i32.const 10240)
      (local.get $pack_cnt)
      (global.get $sample_rate)
      (i32.const 8192)
      (i32.const 9216)
      (i32.const 128)))

    (if (i32.eqz (local.get $first_curve))
      (then (call $emit_byte (i32.const 44)))
    )
    (call $emit_str (i32.const 296) (i32.const 127))
    (local.set $peak_db (f64.const -96.0))
    (local.set $k (i32.const 0))
    (block $cdone
      (loop $clp
        (br_if $cdone (i32.ge_s (local.get $k) (i32.const 128)))
        (if (i32.gt_s (local.get $k) (i32.const 0))
          (then (call $emit_byte (i32.const 44)))
        )
        (local.set $db (f64.add (f64.load (i32.add (i32.const 9216) (i32.mul (local.get $k) (i32.const 8)))) (global.get $preamp_db)))
        (if (f64.gt (local.get $db) (local.get $peak_db))
          (then (local.set $peak_db (local.get $db)))
        )
        (call $emit_byte (i32.const 91))
        (call $emit_f64_2 (f64.load (i32.add (i32.const 8192) (i32.mul (local.get $k) (i32.const 8)))))
        (call $emit_byte (i32.const 44))
        (call $emit_f64_2 (local.get $db))
        (call $emit_byte (i32.const 93))
        (local.set $k (i32.add (local.get $k) (i32.const 1)))
        (br $clp)
      )
    )
    (call $emit_byte (i32.const 93))  ;; ']'
    (call $emit_byte (i32.const 125)) ;; '}'

    ;; Handles array (1..=10)
    (call $emit_str (i32.const 432) (i32.const 13)) ;; ],"handles":[
    (local.set $i (i32.const 0))
    (block $hdone
      (loop $hlp
        (br_if $hdone (i32.ge_s (local.get $i) (i32.const 10)))
        (if (i32.gt_s (local.get $i) (i32.const 0))
          (then (call $emit_byte (i32.const 44)))
        )
        (local.set $pbase (i32.add (i32.const 1280) (i32.mul (local.get $i) (i32.const 40))))
        (call $emit_str (i32.const 524) (i32.const 8)) ;; {"id":"b
        (call $emit_u32 (i32.add (local.get $i) (i32.const 1)))
        (call $emit_str (i32.const 640) (i32.const 11)) ;; ","label":"
        (call $emit_u32 (i32.add (local.get $i) (i32.const 1)))
        (call $emit_str (i32.const 556) (i32.const 11)) ;; ","color":"
        (call $emit_str (i32.add (i32.const 1152) (i32.mul (local.get $i) (i32.const 7))) (i32.const 7))
        (call $emit_str (i32.const 656) (i32.const 6)) ;; ","x":
        (call $emit_f64_2 (f64.load (i32.add (local.get $pbase) (i32.const 8))))
        (call $emit_str (i32.const 664) (i32.const 5)) ;; ,"y":
        (call $emit_f64_2 (f64.load (i32.add (local.get $pbase) (i32.const 16))))
        (call $emit_str (i32.const 672) (i32.const 5)) ;; ,"z":
        (call $emit_f64_2 (f64.load (i32.add (local.get $pbase) (i32.const 24))))
        (call $emit_str (i32.const 680) (i32.const 11)) ;; ,"enabled":
        (call $emit_bool (i32.load (local.get $pbase)))
        (call $emit_byte (i32.const 125))
        (local.set $i (i32.add (local.get $i) (i32.const 1)))
        (br $hlp)
      )
    )

    ;; Summary badges
    (call $emit_str (i32.const 452) (i32.const 29)) ;; ],"summary_badges":["Preamp: 
    (call $emit_f64_2 (global.get $preamp_db))
    (call $emit_str (i32.const 488) (i32.const 12)) ;;  dB","Peak: 
    (call $emit_f64_2 (local.get $peak_db))
    (call $emit_str (i32.const 508) (i32.const 8))  ;;  dB"]}]}} -> ` dB"]}]}`
    (call $pack_out)
  )

  ;; Emit all 51 current settings (`preamp_db` + `b1..b10`) into JSON object body (without braces)
  (func $emit_all_settings_fields
    (local $i i32)
    (local $pbase i32)
    (local $klen i32)
    (call $emit_str (i32.const 60) (i32.const 12)) ;; "preamp_db":
    (call $emit_f64_2 (global.get $preamp_db))
    (local.set $i (i32.const 0))
    (block $done
      (loop $lp
        (br_if $done (i32.ge_s (local.get $i) (i32.const 10)))
        (local.set $pbase (i32.add (i32.const 1280) (i32.mul (local.get $i) (i32.const 40))))

        (call $emit_byte (i32.const 44))
        (local.set $klen (call $build_band_key (local.get $i) (i32.const 0)))
        (call $emit_str (i32.const 1000) (local.get $klen))
        (call $emit_bool (i32.load (local.get $pbase)))

        (call $emit_byte (i32.const 44))
        (local.set $klen (call $build_band_key (local.get $i) (i32.const 1)))
        (call $emit_str (i32.const 1000) (local.get $klen))
        (call $emit_band_type_str (i32.load (i32.add (local.get $pbase) (i32.const 4))))

        (call $emit_byte (i32.const 44))
        (local.set $klen (call $build_band_key (local.get $i) (i32.const 2)))
        (call $emit_str (i32.const 1000) (local.get $klen))
        (call $emit_f64_2 (f64.load (i32.add (local.get $pbase) (i32.const 8))))

        (call $emit_byte (i32.const 44))
        (local.set $klen (call $build_band_key (local.get $i) (i32.const 3)))
        (call $emit_str (i32.const 1000) (local.get $klen))
        (call $emit_f64_2 (f64.load (i32.add (local.get $pbase) (i32.const 16))))

        (call $emit_byte (i32.const 44))
        (local.set $klen (call $build_band_key (local.get $i) (i32.const 4)))
        (call $emit_str (i32.const 1000) (local.get $klen))
        (call $emit_f64_2 (f64.load (i32.add (local.get $pbase) (i32.const 24))))

        (local.set $i (i32.add (local.get $i) (i32.const 1)))
        (br $lp)
      )
    )
  )

  ;; Parse AutoEQ / Equalizer APO / REW preset lines inside JSON-escaped string ($s_ptr .. $s_end).
  ;; Returns count of parsed directives (Preamp + Filter lines).
  (func $parse_autoeq_text (param $s_ptr i32) (param $s_end i32) (result i32)
    (local $pos i32)
    (local $line_end i32)
    (local $cur i32)
    (local $found i32)
    (local $p i32)
    (local $bnum i32)
    (local $pbase i32)
    (local $ch i32)
    (local $ch2 i32)
    (local $enabled i32)
    (local $kind i32)
    (local $val f64)

    (local.set $found (i32.const 0))
    (local.set $pos (local.get $s_ptr))

    (block $all_done
      (loop $line_loop
        (br_if $all_done (i32.ge_s (local.get $pos) (local.get $s_end)))

        ;; Find end of current logical line (actual '\n'=10, '\r'=13, ';'=59, or JSON-escaped "\n" = 92,110)
        (local.set $line_end (local.get $pos))
        (block $le_done
          (loop $le_lp
            (br_if $le_done (i32.ge_s (local.get $line_end) (local.get $s_end)))
            (local.set $ch (i32.load8_u (local.get $line_end)))
            (br_if $le_done (i32.or (i32.eq (local.get $ch) (i32.const 10))
                              (i32.or (i32.eq (local.get $ch) (i32.const 13))
                                      (i32.eq (local.get $ch) (i32.const 59)))))
            (if (i32.and (i32.eq (local.get $ch) (i32.const 92)) ;; '\'
                         (i32.lt_s (i32.add (local.get $line_end) (i32.const 1)) (local.get $s_end)))
              (then
                (local.set $ch2 (i32.load8_u (i32.add (local.get $line_end) (i32.const 1))))
                (br_if $le_done (i32.or (i32.eq (local.get $ch2) (i32.const 110)) ;; 'n'
                                        (i32.eq (local.get $ch2) (i32.const 114)))) ;; 'r'
              )
            )
            (local.set $line_end (i32.add (local.get $line_end) (i32.const 1)))
            (br $le_lp)
          )
        )

        ;; Check for "Preamp:"
        (local.set $p (call $find_after (local.get $pos) (i32.sub (local.get $line_end) (local.get $pos)) (i32.const 964) (i32.const 7)))
        (if (i32.ge_s (local.get $p) (i32.const 0))
          (then
            (local.set $val (call $parse_f64 (local.get $p) (local.get $line_end)))
            (global.set $preamp_db (f64.max (f64.const -24.0) (f64.min (f64.const 12.0) (local.get $val))))
            (local.set $found (i32.add (local.get $found) (i32.const 1)))
          )
          (else
            ;; Check for "Filter"
            (local.set $p (call $find_after (local.get $pos) (i32.sub (local.get $line_end) (local.get $pos)) (i32.const 976) (i32.const 6)))
            (if (i32.ge_s (local.get $p) (i32.const 0))
              (then
                (local.set $bnum (i32.trunc_f64_s (call $parse_f64 (local.get $p) (local.get $line_end))))
                (if (i32.and (i32.ge_s (local.get $bnum) (i32.const 1)) (i32.le_s (local.get $bnum) (i32.const 10)))
                  (then
                    (local.set $pbase (i32.add (i32.const 1280) (i32.mul (i32.sub (local.get $bnum) (i32.const 1)) (i32.const 40))))
                    ;; Find ':' after filter number
                    (local.set $cur (local.get $p))
                    (block $colon_done
                      (loop $colon_lp
                        (br_if $colon_done (i32.ge_s (local.get $cur) (local.get $line_end)))
                        (if (i32.eq (i32.load8_u (local.get $cur)) (i32.const 58))
                          (then
                            (local.set $cur (i32.add (local.get $cur) (i32.const 1)))
                            (br $colon_done)
                          )
                        )
                        (local.set $cur (i32.add (local.get $cur) (i32.const 1)))
                        (br $colon_lp)
                      )
                    )
                    (local.set $cur (call $skip_ws (local.get $cur) (local.get $line_end)))
                    ;; ON / OFF
                    (local.set $enabled (i32.const 1))
                    (if (i32.lt_s (i32.add (local.get $cur) (i32.const 2)) (local.get $line_end))
                      (then
                        (if (i32.and (i32.eq (i32.load8_u (local.get $cur)) (i32.const 79)) ;; 'O'
                                     (i32.eq (i32.load8_u (i32.add (local.get $cur) (i32.const 1))) (i32.const 70))) ;; 'F'
                          (then
                            (local.set $enabled (i32.const 0))
                            (local.set $cur (i32.add (local.get $cur) (i32.const 3)))
                          )
                          (else
                            (if (i32.and (i32.eq (i32.load8_u (local.get $cur)) (i32.const 79)) ;; 'O'
                                         (i32.eq (i32.load8_u (i32.add (local.get $cur) (i32.const 1))) (i32.const 78))) ;; 'N'
                              (then (local.set $cur (i32.add (local.get $cur) (i32.const 2))))
                            )
                          )
                        )
                      )
                    )
                    (local.set $cur (call $skip_ws (local.get $cur) (local.get $line_end)))
                    ;; Type token: PK, LS/LSC, HS/HSC, LP/LPQ, HP/HPQ, NO
                    (local.set $kind (i32.const 0))
                    (if (i32.lt_s (i32.add (local.get $cur) (i32.const 1)) (local.get $line_end))
                      (then
                        (local.set $ch (i32.load8_u (local.get $cur)))
                        (local.set $ch2 (i32.load8_u (i32.add (local.get $cur) (i32.const 1))))
                        (if (i32.and (i32.eq (local.get $ch) (i32.const 76)) (i32.eq (local.get $ch2) (i32.const 83))) ;; LS
                          (then (local.set $kind (i32.const 1)))
                        )
                        (if (i32.and (i32.eq (local.get $ch) (i32.const 72)) (i32.eq (local.get $ch2) (i32.const 83))) ;; HS
                          (then (local.set $kind (i32.const 2)))
                        )
                        (if (i32.and (i32.eq (local.get $ch) (i32.const 76)) (i32.eq (local.get $ch2) (i32.const 80))) ;; LP
                          (then (local.set $kind (i32.const 3)))
                        )
                        (if (i32.and (i32.eq (local.get $ch) (i32.const 72)) (i32.eq (local.get $ch2) (i32.const 80))) ;; HP
                          (then (local.set $kind (i32.const 4)))
                        )
                        (if (i32.and (i32.eq (local.get $ch) (i32.const 78)) (i32.eq (local.get $ch2) (i32.const 79))) ;; NO
                          (then (local.set $kind (i32.const 5)))
                        )
                      )
                    )
                    (i32.store (local.get $pbase) (local.get $enabled))
                    (i32.store (i32.add (local.get $pbase) (i32.const 4)) (local.get $kind))

                    ;; Fc <freq>
                    (local.set $p (call $find_after (local.get $cur) (i32.sub (local.get $line_end) (local.get $cur)) (i32.const 988) (i32.const 2)))
                    (if (i32.ge_s (local.get $p) (i32.const 0))
                      (then
                        (local.set $val (call $parse_f64 (local.get $p) (local.get $line_end)))
                        (f64.store (i32.add (local.get $pbase) (i32.const 8))
                          (f64.max (f64.const 20.0) (f64.min (f64.const 20000.0) (local.get $val))))
                      )
                    )
                    ;; Gain <gain>
                    (local.set $p (call $find_after (local.get $cur) (i32.sub (local.get $line_end) (local.get $cur)) (i32.const 992) (i32.const 4)))
                    (if (i32.ge_s (local.get $p) (i32.const 0))
                      (then
                        (local.set $val (call $parse_f64 (local.get $p) (local.get $line_end)))
                        (f64.store (i32.add (local.get $pbase) (i32.const 16))
                          (f64.max (f64.const -18.0) (f64.min (f64.const 18.0) (local.get $val))))
                      )
                    )
                    ;; Q <q> (scan for " Q " inside line)
                    (local.set $p (local.get $cur))
                    (block $q_done
                      (loop $q_lp
                        (br_if $q_done (i32.ge_s (i32.add (local.get $p) (i32.const 2)) (local.get $line_end)))
                        (if (i32.and
                              (i32.eq (i32.load8_u (local.get $p)) (i32.const 32))
                              (i32.and
                                (i32.eq (i32.load8_u (i32.add (local.get $p) (i32.const 1))) (i32.const 81))
                                (i32.eq (i32.load8_u (i32.add (local.get $p) (i32.const 2))) (i32.const 32))))
                          (then
                            (local.set $val (call $parse_f64 (i32.add (local.get $p) (i32.const 3)) (local.get $line_end)))
                            (f64.store (i32.add (local.get $pbase) (i32.const 24))
                              (f64.max (f64.const 0.2) (f64.min (f64.const 12.0) (local.get $val))))
                            (br $q_done)
                          )
                        )
                        (local.set $p (i32.add (local.get $p) (i32.const 1)))
                        (br $q_lp)
                      )
                    )
                    (local.set $found (i32.add (local.get $found) (i32.const 1)))
                  )
                )
              )
            )
          )
        )

        ;; Advance past line delimiter
        (local.set $pos (local.get $line_end))
        (if (i32.lt_s (local.get $pos) (local.get $s_end))
          (then
            (if (i32.eq (i32.load8_u (local.get $pos)) (i32.const 92))
              (then (local.set $pos (i32.add (local.get $pos) (i32.const 2))))
              (else (local.set $pos (i32.add (local.get $pos) (i32.const 1))))
            )
          )
        )
        (br $line_loop)
      )
    )
    (local.get $found)
  )

  ;; ---------------- res_ui_action ----------------
  (func (export "res_ui_action") (param $req_ptr i32) (param $req_len i32) (result i64)
    (local $end i32)
    (local $act_pos i32)
    (local $pack_cnt i32)
    (local $k i32)
    (local $max_boost f64)
    (local $db f64)
    (local $new_pre f64)
    (local $txt_pos i32)
    (local $txt_end i32)
    (local $ch i32)
    (local $n_parsed i32)

    (local.set $end (i32.add (local.get $req_ptr) (local.get $req_len)))
    (call $parse_config_json (local.get $req_ptr) (local.get $req_len))
    (call $out_reset)

    (local.set $act_pos (call $find_after (local.get $req_ptr) (local.get $req_len) (i32.const 80) (i32.const 13)))
    (if (i32.lt_s (local.get $act_pos) (i32.const 0))
      (then
        (call $emit_str (i32.const 724) (i32.const 23))
        (call $emit_str (i32.const 944) (i32.const 14))
        (call $emit_str (i32.const 752) (i32.const 14))
        (call $emit_byte (i32.const 125)) (call $emit_byte (i32.const 125))
        (return (call $pack_out))
      )
    )

    ;; flatten
    (if (call $starts_with (local.get $act_pos) (local.get $end) (i32.const 188) (i32.const 7))
      (then
        (call $init_default_bands)
        (call $emit_str (i32.const 696) (i32.const 22))
        (call $emit_str (i32.const 772) (i32.const 39))
        (call $emit_str (i32.const 752) (i32.const 14))
        (call $emit_all_settings_fields)
        (call $emit_byte (i32.const 125)) (call $emit_byte (i32.const 125))
        (return (call $pack_out))
      )
    )

    ;; auto_headroom
    (if (call $starts_with (local.get $act_pos) (local.get $end) (i32.const 200) (i32.const 13))
      (then
        (local.set $pack_cnt (call $design_all_biquads))
        (drop (call $host_biquad_response
          (i32.const 10240)
          (local.get $pack_cnt)
          (global.get $sample_rate)
          (i32.const 8192)
          (i32.const 9216)
          (i32.const 128)))
        (local.set $max_boost (f64.const 0.0))
        (local.set $k (i32.const 0))
        (block $mdone
          (loop $mlp
            (br_if $mdone (i32.ge_s (local.get $k) (i32.const 128)))
            (local.set $db (f64.load (i32.add (i32.const 9216) (i32.mul (local.get $k) (i32.const 8)))))
            (if (f64.gt (local.get $db) (local.get $max_boost))
              (then (local.set $max_boost (local.get $db)))
            )
            (local.set $k (i32.add (local.get $k) (i32.const 1)))
            (br $mlp)
          )
        )
        ;; Round up to nearest 0.1 dB and negate
        (local.set $new_pre (f64.neg (f64.div (f64.ceil (f64.mul (local.get $max_boost) (f64.const 10.0))) (f64.const 10.0))))
        (local.set $new_pre (f64.max (f64.const -24.0) (f64.min (f64.const 0.0) (local.get $new_pre))))
        (global.set $preamp_db (local.get $new_pre))

        (call $emit_str (i32.const 696) (i32.const 22))
        (call $emit_str (i32.const 816) (i32.const 37))
        (call $emit_f64_2 (local.get $new_pre))
        (call $emit_byte (i32.const 32)) (call $emit_byte (i32.const 100)) (call $emit_byte (i32.const 66))
        (call $emit_str (i32.const 752) (i32.const 14))
        (call $emit_str (i32.const 60) (i32.const 12))
        (call $emit_f64_2 (local.get $new_pre))
        (call $emit_byte (i32.const 125)) (call $emit_byte (i32.const 125))
        (return (call $pack_out))
      )
    )

    ;; import_autoeq
    (if (call $starts_with (local.get $act_pos) (local.get $end) (i32.const 216) (i32.const 13))
      (then
        (local.set $txt_pos (call $find_after (local.get $req_ptr) (local.get $req_len) (i32.const 100) (i32.const 14)))
        (if (i32.ge_s (local.get $txt_pos) (i32.const 0))
          (then
            ;; Scan to closing unescaped '"'
            (local.set $txt_end (local.get $txt_pos))
            (block $sdone
              (loop $slp
                (br_if $sdone (i32.ge_s (local.get $txt_end) (local.get $end)))
                (local.set $ch (i32.load8_u (local.get $txt_end)))
                (if (i32.eq (local.get $ch) (i32.const 92)) ;; '\' escape
                  (then
                    (local.set $txt_end (i32.add (local.get $txt_end) (i32.const 2)))
                    (br $slp)
                  )
                )
                (br_if $sdone (i32.eq (local.get $ch) (i32.const 34)))
                (local.set $txt_end (i32.add (local.get $txt_end) (i32.const 1)))
                (br $slp)
              )
            )
            (local.set $n_parsed (call $parse_autoeq_text (local.get $txt_pos) (local.get $txt_end)))
            (if (i32.gt_s (local.get $n_parsed) (i32.const 0))
              (then
                (call $emit_str (i32.const 696) (i32.const 22))
                (call $emit_str (i32.const 860) (i32.const 28))
                (call $emit_str (i32.const 752) (i32.const 14))
                (call $emit_all_settings_fields)
                (call $emit_byte (i32.const 125)) (call $emit_byte (i32.const 125))
                (return (call $pack_out))
              )
            )
          )
        )
        (call $emit_str (i32.const 724) (i32.const 23))
        (call $emit_str (i32.const 896) (i32.const 40))
        (call $emit_str (i32.const 752) (i32.const 14))
        (call $emit_byte (i32.const 125)) (call $emit_byte (i32.const 125))
        (return (call $pack_out))
      )
    )

    ;; Unknown action
    (call $emit_str (i32.const 724) (i32.const 23))
    (call $emit_str (i32.const 944) (i32.const 14))
    (call $emit_str (i32.const 752) (i32.const 14))
    (call $emit_byte (i32.const 125)) (call $emit_byte (i32.const 125))
    (call $pack_out)
  )
)
