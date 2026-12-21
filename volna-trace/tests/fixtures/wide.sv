// Generate with Verilator 5.048 using --binary --trace-fst --timing wide.sv, then run obj_dir/Vwide.
module wide;
  typedef enum logic [1:0] { IDLE = 0, RUN = 2 } phase_t;
  phase_t phase;
  logic [256:0] bus;
  initial begin
    $dumpfile("wide.fst");
    $dumpvars(0, wide);
    phase = IDLE;
    bus = 257'd1;
    #5 phase = RUN;
    bus = 257'd1 << 256;
    #5 $finish;
  end
endmodule
