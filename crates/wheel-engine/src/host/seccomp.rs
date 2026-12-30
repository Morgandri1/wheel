// Copyright Morgan Metz
// Licensed under the PolyForm Noncommercial License 1.0.0.
// See the LICENSE file or https://polyformproject.org/licenses/noncommercial/1.0.0

//! The seccomp filter that confines a project engine's `CAP_SETUID`/`CAP_SETGID` to its own uid
//! block (finding 070, plan `engine-uid-split.md` Mechanism 2).
//!
//! The engine keeps those two capabilities so it can drop each node's children to that node's uid.
//! Unfiltered, they would let it become root or another tenant. The host installs this filter
//! before exec'ing the engine; every child inherits it.
//!
//! With `base` the block's first uid:
//! - `set{,re,res,fs}uid` accept only `base` and `[base + 2, base + 64)`;
//! - `set{,re,res,fs}gid` accept only `base`, `base + 1` (the agent group) and the system gids
//!   `[base + 61, base + 64)`;
//! - `-1` ("unchanged") is accepted where the call defines it;
//! - `setgroups` accepts a list of at most 60 gids (BPF cannot read the list itself, so its content
//!   is the spawn path's job, verified in the child before exec);
//! - `CLONE_NEWUSER` on `clone`, `unshare` and `setns` (and `setns` with any namespace type) is
//!   refused, since a uid map written with `CAP_SETUID` could name any uid;
//! - `clone3` answers `ENOSYS`, because its flags live in memory the filter cannot inspect, so libc
//!   falls back to `clone`;
//! - `mq_open` is refused: a POSIX message queue outlives its creator in a namespace every tenant
//!   shares, out of reach of a slot's recycle sweep;
//! - `io_uring_setup`, `io_uring_enter` and `io_uring_register` answer `ENOSYS`: io_uring runs
//!   operations without passing them through this filter;
//! - any ABI other than native x86_64 kills the process.
//!
//! uid arguments are compared on their low 32 bits, which is all the kernel reads.

use std::io;

/// Uids per project block. The slot layout (engine, agent group, node slots, system uid) assumes it.
pub const BLOCK: u32 = crate::host::config::UID_BLOCK;

const AUDIT_ARCH_X86_64: u32 = 0xC000_003E;
const X32_SYSCALL_BIT: u32 = 0x4000_0000;
const UNCHANGED: u32 = u32::MAX;
const MAX_GROUPS: u32 = 60;
/// The first system uid/gid (fetch, vault credentials, Builder); each runs in its own gid.
const FIRST_SYSTEM: u32 = 61;

const OFFSET_NR: u32 = 0;
const OFFSET_ARCH: u32 = 4;

fn offset_arg_low(index: u32) -> u32 {
    16 + 8 * index
}

/// Which ids a `set*id` argument may take.
#[derive(Clone, Copy)]
enum Ids {
    Uid,
    Gid,
}

#[derive(Clone, Copy)]
enum Label {
    Allow,
    Deny,
    Kill,
    NoSys,
    Here(usize),
}

enum Insn {
    Load(u32),
    Ret(u32),
    Jump {
        op: u16,
        k: u32,
        yes: Label,
        no: Label,
    },
}

#[derive(Default)]
struct Program {
    insns: Vec<Insn>,
    next_mark: usize,
    marks: Vec<(usize, usize)>,
}

impl Program {
    fn load(&mut self, offset: u32) {
        self.insns.push(Insn::Load(offset));
    }

    fn jump(&mut self, op: u16, k: u32, yes: Label, no: Label) {
        self.insns.push(Insn::Jump { op, k, yes, no });
    }

    fn new_mark(&mut self) -> Label {
        self.next_mark += 1;
        Label::Here(self.next_mark)
    }

    fn place(&mut self, mark: Label) {
        if let Label::Here(id) = mark {
            self.marks.push((id, self.insns.len()));
        }
    }

    /// Falls through when argument `index` is an id this block may use; jumps to Deny otherwise.
    fn check_id(&mut self, base: u32, ids: Ids, index: u32, unchanged_ok: bool) {
        let ok = self.new_mark();
        self.load(offset_arg_low(index));
        if unchanged_ok {
            self.jump(EQ, UNCHANGED, ok, Label::Here(0));
        }
        self.jump(EQ, base, ok, Label::Here(0));
        match ids {
            Ids::Uid => {
                self.jump(GE, base + 2, Label::Here(0), Label::Deny);
                self.jump(GE, base + BLOCK, Label::Deny, ok);
            }
            Ids::Gid => {
                self.jump(EQ, base + 1, ok, Label::Here(0));
                self.jump(GE, base + FIRST_SYSTEM, Label::Here(0), Label::Deny);
                self.jump(GE, base + BLOCK, Label::Deny, ok);
            }
        }
        self.place(ok);
    }

    fn syscall(&mut self, nr: i64, body: impl FnOnce(&mut Self)) {
        let skip = self.new_mark();
        self.load(OFFSET_NR);
        self.jump(EQ, nr as u32, Label::Here(0), skip);
        body(self);
        self.insns.push(Insn::Ret(libc::SECCOMP_RET_ALLOW));
        self.place(skip);
    }

    fn assemble(self) -> Result<Vec<libc::sock_filter>, String> {
        let ret_allow = self.insns.len();
        let (deny, kill, nosys) = (ret_allow + 1, ret_allow + 2, ret_allow + 3);
        let position = |pc: usize, label: Label| -> Result<u8, String> {
            let target = match label {
                Label::Here(0) => pc + 1,
                Label::Here(id) => self
                    .marks
                    .iter()
                    .find(|(m, _)| *m == id)
                    .map(|(_, at)| *at)
                    .ok_or_else(|| format!("unplaced mark {id}"))?,
                Label::Allow => ret_allow,
                Label::Deny => deny,
                Label::Kill => kill,
                Label::NoSys => nosys,
            };
            target
                .checked_sub(pc + 1)
                .and_then(|d| u8::try_from(d).ok())
                .ok_or_else(|| format!("jump from {pc} to {target} out of range"))
        };
        let mut out = Vec::with_capacity(self.insns.len() + 4);
        for (pc, insn) in self.insns.iter().enumerate() {
            out.push(match *insn {
                Insn::Load(offset) => stmt(LD_ABS, offset),
                Insn::Ret(value) => stmt(RET, value),
                Insn::Jump { op, k, yes, no } => libc::sock_filter {
                    code: op,
                    jt: position(pc, yes)?,
                    jf: position(pc, no)?,
                    k,
                },
            });
        }
        out.push(stmt(RET, libc::SECCOMP_RET_ALLOW));
        out.push(stmt(RET, libc::SECCOMP_RET_ERRNO | libc::EPERM as u32));
        out.push(stmt(RET, libc::SECCOMP_RET_KILL_PROCESS));
        out.push(stmt(RET, libc::SECCOMP_RET_ERRNO | libc::ENOSYS as u32));
        Ok(out)
    }
}

const LD_ABS: u16 = (libc::BPF_LD | libc::BPF_W | libc::BPF_ABS) as u16;
const RET: u16 = (libc::BPF_RET | libc::BPF_K) as u16;
const EQ: u16 = (libc::BPF_JMP | libc::BPF_JEQ | libc::BPF_K) as u16;
const GE: u16 = (libc::BPF_JMP | libc::BPF_JGE | libc::BPF_K) as u16;
const GT: u16 = (libc::BPF_JMP | libc::BPF_JGT | libc::BPF_K) as u16;
const SET: u16 = (libc::BPF_JMP | libc::BPF_JSET | libc::BPF_K) as u16;

fn stmt(code: u16, k: u32) -> libc::sock_filter {
    libc::sock_filter {
        code,
        jt: 0,
        jf: 0,
        k,
    }
}

/// The filter for the block starting at `base`. Refuses a block that would wrap past `u32::MAX`
/// or reach the "unchanged" sentinel.
pub fn block_filter(base: u32) -> Result<Vec<libc::sock_filter>, String> {
    if base.checked_add(BLOCK).is_none_or(|end| end == UNCHANGED) || base == 0 {
        return Err(format!("uid block at {base} is not usable"));
    }
    let mut p = Program::default();
    p.load(OFFSET_ARCH);
    p.jump(EQ, AUDIT_ARCH_X86_64, Label::Here(0), Label::Kill);
    p.load(OFFSET_NR);
    p.jump(GE, X32_SYSCALL_BIT, Label::Kill, Label::Here(0));

    p.syscall(libc::SYS_setuid, |p| p.check_id(base, Ids::Uid, 0, false));
    p.syscall(libc::SYS_setfsuid, |p| p.check_id(base, Ids::Uid, 0, true));
    p.syscall(libc::SYS_setreuid, |p| {
        (0..2).for_each(|i| p.check_id(base, Ids::Uid, i, true))
    });
    p.syscall(libc::SYS_setresuid, |p| {
        (0..3).for_each(|i| p.check_id(base, Ids::Uid, i, true))
    });
    p.syscall(libc::SYS_setgid, |p| p.check_id(base, Ids::Gid, 0, false));
    p.syscall(libc::SYS_setfsgid, |p| p.check_id(base, Ids::Gid, 0, true));
    p.syscall(libc::SYS_setregid, |p| {
        (0..2).for_each(|i| p.check_id(base, Ids::Gid, i, true))
    });
    p.syscall(libc::SYS_setresgid, |p| {
        (0..3).for_each(|i| p.check_id(base, Ids::Gid, i, true))
    });
    p.syscall(libc::SYS_setgroups, |p| {
        p.load(offset_arg_low(0));
        p.jump(GT, MAX_GROUPS, Label::Deny, Label::Here(0));
    });
    let new_user = libc::CLONE_NEWUSER as u32;
    p.syscall(libc::SYS_clone, |p| {
        p.load(offset_arg_low(0));
        p.jump(SET, new_user, Label::Deny, Label::Here(0));
    });
    p.syscall(libc::SYS_unshare, |p| {
        p.load(offset_arg_low(0));
        p.jump(SET, new_user, Label::Deny, Label::Here(0));
    });
    p.syscall(libc::SYS_setns, |p| {
        p.load(offset_arg_low(1));
        p.jump(EQ, 0, Label::Deny, Label::Here(0));
        p.jump(SET, new_user, Label::Deny, Label::Here(0));
    });
    p.load(OFFSET_NR);
    p.jump(EQ, libc::SYS_mq_open as u32, Label::Deny, Label::Here(0));
    for unseen in [
        libc::SYS_io_uring_setup,
        libc::SYS_io_uring_enter,
        libc::SYS_io_uring_register,
    ] {
        p.jump(EQ, unseen as u32, Label::NoSys, Label::Here(0));
    }
    p.jump(EQ, libc::SYS_clone3 as u32, Label::NoSys, Label::Allow);
    p.assemble()
}

/// Installs `filter` on the calling thread. Requires `no_new_privs` (or `CAP_SYS_ADMIN`).
///
/// Async-signal-safe: meant for a `pre_exec` closure, with `filter` built before the fork.
pub fn install(filter: &[libc::sock_filter]) -> io::Result<()> {
    let prog = libc::sock_fprog {
        len: filter.len() as u16,
        filter: filter.as_ptr() as *mut libc::sock_filter,
    };
    // SAFETY: `prog` points at `filter`, which outlives the call; the kernel copies it.
    let rc = unsafe {
        libc::syscall(
            libc::SYS_seccomp,
            libc::SECCOMP_SET_MODE_FILTER,
            0,
            &prog as *const libc::sock_fprog,
        )
    };
    if rc != 0 {
        return Err(io::Error::last_os_error());
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    const BASE: u32 = 20_000;

    #[derive(Debug, PartialEq)]
    enum Verdict {
        Allow,
        Errno(u32),
        Kill,
    }

    /// A classic-BPF interpreter covering the instructions the filter uses, so the allow/deny
    /// table is checked exhaustively without loading anything into a kernel.
    fn run(filter: &[libc::sock_filter], arch: u32, nr: u32, args: [u64; 6]) -> Verdict {
        let word = |offset: u32| -> u32 {
            match offset {
                OFFSET_NR => nr,
                OFFSET_ARCH => arch,
                o if (16..64).contains(&o) => {
                    let arg = args[((o - 16) / 8) as usize];
                    if (o - 16) % 8 == 0 {
                        arg as u32
                    } else {
                        (arg >> 32) as u32
                    }
                }
                o => panic!("load from unexpected offset {o}"),
            }
        };
        let (mut pc, mut acc) = (0usize, 0u32);
        loop {
            let i = filter[pc];
            match i.code {
                LD_ABS => acc = word(i.k),
                RET => {
                    return match i.k & libc::SECCOMP_RET_ACTION_FULL {
                        libc::SECCOMP_RET_ALLOW => Verdict::Allow,
                        libc::SECCOMP_RET_ERRNO => Verdict::Errno(i.k & libc::SECCOMP_RET_DATA),
                        libc::SECCOMP_RET_KILL_PROCESS => Verdict::Kill,
                        other => panic!("unexpected action {other:#x}"),
                    }
                }
                EQ | GE | GT | SET => {
                    let taken = match i.code {
                        EQ => acc == i.k,
                        GE => acc >= i.k,
                        GT => acc > i.k,
                        _ => acc & i.k != 0,
                    };
                    pc += if taken { i.jt } else { i.jf } as usize;
                }
                other => panic!("unexpected opcode {other:#x}"),
            }
            pc += 1;
        }
    }

    fn call(nr: i64, args: &[u64]) -> Verdict {
        let mut all = [0u64; 6];
        all[..args.len()].copy_from_slice(args);
        run(
            &block_filter(BASE).unwrap(),
            AUDIT_ARCH_X86_64,
            nr as u32,
            all,
        )
    }

    const EPERM: Verdict = Verdict::Errno(libc::EPERM as u32);
    const M1: u64 = u32::MAX as u64;

    #[test]
    fn setuid_reaches_the_engine_and_node_slots_only() {
        let b = BASE as u64;
        for uid in [b, b + 2, b + 30, b + 63] {
            assert_eq!(call(libc::SYS_setuid, &[uid]), Verdict::Allow, "{uid}");
        }
        for uid in [0, b - 1, b + 1, b + 64, b + 64 * 5, M1] {
            assert_eq!(call(libc::SYS_setuid, &[uid]), EPERM, "{uid}");
        }
    }

    #[test]
    fn every_argument_of_the_multi_id_calls_is_checked() {
        let b = BASE as u64;
        assert_eq!(
            call(libc::SYS_setresuid, &[b + 2, b + 2, b + 2]),
            Verdict::Allow
        );
        assert_eq!(call(libc::SYS_setresuid, &[M1, M1, b]), Verdict::Allow);
        for bad in 0..3 {
            let mut args = [b + 2; 3];
            args[bad] = 0;
            assert_eq!(call(libc::SYS_setresuid, &args), EPERM, "arg {bad}");
        }
        assert_eq!(call(libc::SYS_setreuid, &[b, 0]), EPERM);
        assert_eq!(call(libc::SYS_setreuid, &[M1, b + 3]), Verdict::Allow);
        assert_eq!(call(libc::SYS_setfsuid, &[0]), EPERM);
        assert_eq!(call(libc::SYS_setfsuid, &[M1]), Verdict::Allow);
    }

    #[test]
    fn gids_are_the_engine_the_agent_group_and_the_system_gids_only() {
        let b = BASE as u64;
        for gid in [b, b + 1, b + 61, b + 62, b + 63] {
            assert_eq!(call(libc::SYS_setgid, &[gid]), Verdict::Allow);
            assert_eq!(call(libc::SYS_setresgid, &[gid, gid, gid]), Verdict::Allow);
        }
        for gid in [0, b + 2, b + 60, b + 64, b - 1, M1] {
            assert_eq!(call(libc::SYS_setgid, &[gid]), EPERM, "{gid}");
        }
        assert_eq!(call(libc::SYS_setresgid, &[b, b + 1, 0]), EPERM);
        assert_eq!(call(libc::SYS_setregid, &[M1, b + 1]), Verdict::Allow);
        assert_eq!(call(libc::SYS_setfsgid, &[b + 5]), EPERM);
    }

    #[test]
    fn only_the_low_32_bits_of_an_id_count() {
        let high = 1u64 << 32;
        assert_eq!(call(libc::SYS_setuid, &[high]), EPERM, "low word is 0");
        assert_eq!(
            call(libc::SYS_setuid, &[high | BASE as u64]),
            Verdict::Allow,
            "the kernel reads BASE"
        );
    }

    #[test]
    fn setgroups_is_bounded_by_size() {
        assert_eq!(call(libc::SYS_setgroups, &[0, 0]), Verdict::Allow);
        assert_eq!(call(libc::SYS_setgroups, &[60, 0]), Verdict::Allow);
        assert_eq!(call(libc::SYS_setgroups, &[61, 0]), EPERM);
    }

    #[test]
    fn no_new_user_namespace_by_any_route() {
        let user = libc::CLONE_NEWUSER as u64;
        let net = libc::CLONE_NEWNET as u64;
        assert_eq!(call(libc::SYS_unshare, &[user]), EPERM);
        assert_eq!(call(libc::SYS_unshare, &[user | net]), EPERM);
        assert_eq!(call(libc::SYS_unshare, &[net]), Verdict::Allow);
        assert_eq!(call(libc::SYS_clone, &[user | 17]), EPERM);
        assert_eq!(call(libc::SYS_clone, &[17]), Verdict::Allow);
        assert_eq!(call(libc::SYS_setns, &[3, user]), EPERM);
        assert_eq!(call(libc::SYS_setns, &[3, 0]), EPERM, "0 means any type");
        assert_eq!(call(libc::SYS_setns, &[3, net]), Verdict::Allow);
        assert_eq!(
            call(libc::SYS_clone3, &[0, 88]),
            Verdict::Errno(libc::ENOSYS as u32)
        );
        for nr in [
            libc::SYS_io_uring_setup,
            libc::SYS_io_uring_enter,
            libc::SYS_io_uring_register,
        ] {
            assert_eq!(
                call(nr, &[0, 0]),
                Verdict::Errno(libc::ENOSYS as u32),
                "{nr}"
            );
        }
    }

    #[test]
    fn posix_message_queues_are_refused() {
        assert_eq!(call(libc::SYS_mq_open, &[0, 0o100, 0o600, 0]), EPERM);
        assert_eq!(call(libc::SYS_mq_unlink, &[0]), Verdict::Allow);
    }

    #[test]
    fn foreign_abis_are_killed() {
        let filter = block_filter(BASE).unwrap();
        const AUDIT_ARCH_I386: u32 = 0x4000_0003;
        assert_eq!(run(&filter, AUDIT_ARCH_I386, 23, [0; 6]), Verdict::Kill);
        assert_eq!(
            run(
                &filter,
                AUDIT_ARCH_X86_64,
                X32_SYSCALL_BIT | libc::SYS_setuid as u32,
                [0; 6]
            ),
            Verdict::Kill
        );
    }

    #[test]
    fn everything_else_is_left_alone() {
        assert_eq!(call(libc::SYS_getuid, &[]), Verdict::Allow);
        assert_eq!(call(libc::SYS_openat, &[0, 0, 0]), Verdict::Allow);
    }

    #[test]
    fn unusable_blocks_are_refused() {
        assert!(block_filter(0).is_err());
        assert!(block_filter(u32::MAX - 64).is_err());
        assert!(block_filter(u32::MAX - 65).is_ok());
    }

    /// The real kernel agrees with the interpreter. Unprivileged: `setuid(getuid())` normally
    /// succeeds, so its failure under a filter for a block that excludes our uid proves the
    /// filter is what refused it.
    #[test]
    fn the_loaded_filter_refuses_what_the_table_says() {
        let me = unsafe { libc::getuid() };
        let base = if me > 1000 && me < 0x7fff_0000 {
            me + 1000
        } else {
            30_000
        };
        let filter = block_filter(base).unwrap();
        // SAFETY: the child only makes raw syscalls and exits with `_exit`.
        let pid = unsafe { libc::fork() };
        assert!(pid >= 0, "fork");
        if pid == 0 {
            let code = unsafe {
                let mut code = 0;
                if libc::prctl(libc::PR_SET_NO_NEW_PRIVS, 1, 0, 0, 0) != 0
                    || install(&filter).is_err()
                {
                    libc::_exit(100);
                }
                let errno = || *libc::__errno_location();
                if libc::setuid(me) != -1 || errno() != libc::EPERM {
                    code |= 1;
                }
                if libc::unshare(libc::CLONE_NEWUSER) != -1 || errno() != libc::EPERM {
                    code |= 2;
                }
                if libc::syscall(libc::SYS_clone3, 0, 0) != -1 || errno() != libc::ENOSYS {
                    code |= 4;
                }
                if libc::getuid() != me {
                    code |= 8;
                }
                code
            };
            unsafe { libc::_exit(code) };
        }
        let mut status = 0;
        assert_eq!(unsafe { libc::waitpid(pid, &mut status, 0) }, pid);
        assert!(libc::WIFEXITED(status), "child died: {status:#x}");
        assert_eq!(
            libc::WEXITSTATUS(status),
            0,
            "bits: 1 setuid, 2 unshare, 4 clone3, 8 getuid, 100 load"
        );
    }
}
