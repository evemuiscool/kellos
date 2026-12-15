//! Classic BPF as seccomp uses it: the checker a filter must pass to be installed, and
//! the interpreter that runs it over a system call.
//!
//! The rules are Linux's (bpf_check_classic, check_load_and_stores and
//! seccomp_check_filter), so a filter Linux takes is taken here and means the same. Jumps
//! only go forward, so a filter ends after at most as many steps as it has instructions.
//!
//! Nothing here depends on the rest of the kernel: the file also builds on a host, for
//! testing.
use alloc::vec;

/// `struct sock_filter`.
#[repr(C)]
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct Insn { pub code: u16, pub jt: u8, pub jf: u8, pub k: u32 }

/// Most instructions in one program (BPF_MAXINSNS).
pub const MAX_INSNS: usize = 4096;
/// Scratch words (BPF_MEMWORDS).
const MEMWORDS: u32 = 16;

/// `struct seccomp_data` as 32-bit words: nr, arch, instruction_pointer (low, high), then
/// six arguments (low, high).
pub type Data = [u32; 16];
const DATA_BYTES: u32 = 64;

// Instruction codes: class | size/op | mode/source.
const LD_IMM: u16 = 0x00;
const LDX_IMM: u16 = 0x01;
const ST: u16 = 0x02;
const STX: u16 = 0x03;
const LD_ABS: u16 = 0x20;
const LD_MEM: u16 = 0x60;
const LDX_MEM: u16 = 0x61;
const LD_LEN: u16 = 0x80;
const LDX_LEN: u16 = 0x81;
const RET_K: u16 = 0x06;
const RET_A: u16 = 0x16;
const TAX: u16 = 0x07;
const TXA: u16 = 0x87;
const JA: u16 = 0x05;
/// The source bit of ALU and JMP instructions: X instead of K.
const SRC_X: u16 = 0x08;
const JEQ: u16 = 0x15;
const JGT: u16 = 0x25;
const JGE: u16 = 0x35;
const JSET: u16 = 0x45;
const ADD: u16 = 0x04;
const SUB: u16 = 0x14;
const MUL: u16 = 0x24;
const DIV: u16 = 0x34;
const OR: u16 = 0x44;
const AND: u16 = 0x54;
const LSH: u16 = 0x64;
const RSH: u16 = 0x74;
const NEG: u16 = 0x84;
const XOR: u16 = 0xa4;

fn is_cond_jump(code: u16) -> bool { matches!(code & !SRC_X, JEQ | JGT | JGE | JSET) }

/// May this program be installed? `run` relies on it: every instruction is known, jumps
/// and memory accesses are in range, and the last instruction returns.
pub fn check(prog: &[Insn]) -> bool {
    let n = prog.len();
    if n == 0 || n > MAX_INSNS || !matches!(prog[n - 1].code, RET_K | RET_A) { return false; }
    // The scratch words stored to on every path to each instruction: reading another one
    // is refused, like on Linux.
    let mut on_entry = vec![u16::MAX; n];
    let mut stored = 0u16;
    for (pc, i) in prog.iter().enumerate() {
        stored &= on_entry[pc];
        let left = n - pc - 1; // instructions after this one
        match i.code {
            LD_ABS => if i.k >= DATA_BYTES || i.k % 4 != 0 { return false; },
            LD_IMM | LDX_IMM | LD_LEN | LDX_LEN | RET_K | RET_A | TAX | TXA | NEG => {}
            ST | STX => {
                if i.k >= MEMWORDS { return false; }
                stored |= 1 << i.k;
            }
            LD_MEM | LDX_MEM => if i.k >= MEMWORDS || stored & (1 << i.k) == 0 { return false; },
            JA => {
                if i.k as usize >= left { return false; }
                on_entry[pc + 1 + i.k as usize] &= stored;
                stored = u16::MAX; // what follows is only reached by other jumps
            }
            c if is_cond_jump(c) => {
                for off in [i.jt as usize, i.jf as usize] {
                    if off >= left { return false; }
                    on_entry[pc + 1 + off] &= stored;
                }
                stored = u16::MAX;
            }
            DIV => if i.k == 0 { return false; },
            LSH | RSH => if i.k >= 32 { return false; },
            c if matches!(c & !SRC_X, ADD | SUB | MUL | DIV | OR | AND | LSH | RSH | XOR) => {}
            _ => return false,
        }
    }
    true
}

/// Run a program that passed `check` and return its verdict. Anything impossible in a
/// checked program gives 0, the strictest verdict but one (SECCOMP_RET_KILL_THREAD).
pub fn run(prog: &[Insn], data: &Data) -> u32 {
    let (mut a, mut x, mut mem) = (0u32, 0u32, [0u32; MEMWORDS as usize]);
    let mut pc = 0usize;
    while let Some(i) = prog.get(pc) {
        pc += 1;
        let src = if i.code & SRC_X != 0 { x } else { i.k };
        match i.code {
            LD_ABS => a = match data.get(i.k as usize / 4) { Some(&w) => w, None => return 0 },
            LD_IMM => a = i.k,
            LDX_IMM => x = i.k,
            LD_LEN => a = DATA_BYTES,
            LDX_LEN => x = DATA_BYTES,
            LD_MEM => a = mem[(i.k % MEMWORDS) as usize],
            LDX_MEM => x = mem[(i.k % MEMWORDS) as usize],
            ST => mem[(i.k % MEMWORDS) as usize] = a,
            STX => mem[(i.k % MEMWORDS) as usize] = x,
            RET_K => return i.k,
            RET_A => return a,
            TAX => x = a,
            TXA => a = x,
            NEG => a = a.wrapping_neg(),
            JA => pc += i.k as usize,
            c => {
                let taken = match c & !SRC_X {
                    JEQ => a == src,
                    JGT => a > src,
                    JGE => a >= src,
                    JSET => a & src != 0,
                    op => {
                        a = match op {
                            ADD => a.wrapping_add(src),
                            SUB => a.wrapping_sub(src),
                            MUL => a.wrapping_mul(src),
                            // Division by a zero X ends the program with 0, like Linux.
                            DIV => match a.checked_div(src) { Some(q) => q, None => return 0 },
                            OR => a | src,
                            AND => a & src,
                            LSH => a.wrapping_shl(src),
                            RSH => a.wrapping_shr(src),
                            XOR => a ^ src,
                            _ => return 0,
                        };
                        continue;
                    }
                };
                pc += if taken { i.jt } else { i.jf } as usize;
            }
        }
    }
    0
}
