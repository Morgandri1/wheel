/* Throwaway: log every connect() and DNS query of a process tree. usage: conntrace LOG cmd... */
#define _GNU_SOURCE
#include <arpa/inet.h>
#include <linux/ptrace.h>
#include <signal.h>
#include <stdio.h>
#include <stdlib.h>
#include <string.h>
#include <sys/socket.h>
#include <sys/syscall.h>
#include <sys/uio.h>
#include <sys/wait.h>
#include <unistd.h>
extern long ptrace(int, ...);
#define TRACEME 0
#define O_ALL (0x01 | 0x02 | 0x04 | 0x08 | 0x10 | 0x00100000) /* sysgood fork vfork clone exec exitkill */
static FILE *out;
static int rd(pid_t p, unsigned long addr, void *buf, size_t n) {
    struct iovec l = {buf, n}, r = {(void *)addr, n};
    return addr && process_vm_readv(p, &l, 1, &r, 1, 0) == (ssize_t)n;
}
static void addr(pid_t p, const char *how, unsigned long a, size_t len) {
    struct sockaddr_storage s = {0}; char ip[64];
    if (len < 4 || len > sizeof s || !rd(p, a, &s, len)) return;
    if (s.ss_family == AF_INET) { struct sockaddr_in *i = (void *)&s; inet_ntop(AF_INET, &i->sin_addr, ip, sizeof ip); fprintf(out, "%s %s %d\n", how, ip, ntohs(i->sin_port)); }
    if (s.ss_family == AF_INET6) { struct sockaddr_in6 *i = (void *)&s; inet_ntop(AF_INET6, &i->sin6_addr, ip, sizeof ip); fprintf(out, "%s %s %d\n", how, ip, ntohs(i->sin6_port)); }
}
static const char *kind(pid_t p, int fd) {
    int pidfd = syscall(SYS_pidfd_open, p, 0);
    if (pidfd < 0) { /* a thread: open its leader */
        char path[64], line[128]; int tgid = 0; snprintf(path, sizeof path, "/proc/%d/status", p);
        FILE *f = fopen(path, "r"); while (f && fgets(line, sizeof line, f)) if (sscanf(line, "Tgid: %d", &tgid) == 1) break;
        if (f) fclose(f);
        pidfd = syscall(SYS_pidfd_open, tgid, 0);
    }
    int mine = syscall(SYS_pidfd_getfd, pidfd, fd, 0), t = 0; socklen_t n = sizeof t;
    const char *r = "?";
    if (mine >= 0 && !getsockopt(mine, SOL_SOCKET, SO_TYPE, &t, &n)) r = t == SOCK_STREAM ? "tcp" : t == SOCK_DGRAM ? "udp" : "other";
    if (mine >= 0) close(mine);
    if (pidfd >= 0) close(pidfd);
    return r;
}
static void payload(pid_t p, unsigned long a, size_t n) {
    unsigned char b[512];
    if (n < 17 || n > sizeof b || !rd(p, a, b, n)) return;
    if (b[2] != 0x01 || (b[3] & 0xdf) != 0 || b[4] != 0 || b[5] != 1 || b[6] || b[7] || b[8] || b[9]) return; /* a DNS query */
    fputs("DNS ", out);
    for (size_t i = 12; i < n && b[i]; i += b[i] + 1) { fwrite(b + i + 1, 1, b[i] < n - i ? b[i] : 0, out); fputc('.', out); }
    fputc('\n', out);
}
static void message(pid_t p, unsigned long a) {
    struct msghdr m; struct iovec v;
    if (!rd(p, a, &m, sizeof m)) return;
    if (m.msg_name) addr(p, "SENDTO", (unsigned long)m.msg_name, m.msg_namelen);
    if (m.msg_iovlen && rd(p, (unsigned long)m.msg_iov, &v, sizeof v)) payload(p, (unsigned long)v.iov_base, v.iov_len);
}
int main(int argc, char **argv) {
    out = fopen(argv[1], "a"); setvbuf(out, NULL, _IOLBF, 0);
    pid_t child = fork();
    if (!child) { ptrace(TRACEME, 0, 0, 0); raise(SIGSTOP); execvp(argv[2], argv + 2); _exit(127); }
    int st; waitpid(child, &st, 0);
    ptrace(PTRACE_SETOPTIONS, child, 0, (void *)O_ALL); ptrace(PTRACE_SYSCALL, child, 0, 0);
    static unsigned char seen[1 << 22]; seen[child] = 1;
    for (;;) {
        pid_t p = waitpid(-1, &st, __WALL);
        if (p < 0) return 0;
        if (!WIFSTOPPED(st)) continue;
        int sig = WSTOPSIG(st), deliver = 0;
        if (sig == (SIGTRAP | 0x80)) {
            struct ptrace_syscall_info i;
            if (ptrace(PTRACE_GET_SYSCALL_INFO, p, (void *)sizeof i, &i) > 0 && i.op == PTRACE_SYSCALL_INFO_ENTRY) {
                unsigned long *x = (unsigned long *)i.entry.args;
                if (i.entry.nr == SYS_connect) { char how[16]; snprintf(how, sizeof how, "CONNECT-%s", kind(p, x[0])); addr(p, how, x[1], x[2]); }
                if (i.entry.nr == SYS_sendto) { if (x[4]) addr(p, "SENDTO", x[4], x[5]); payload(p, x[1], x[2]); }
                if (i.entry.nr == SYS_write) payload(p, x[1], x[2]);
                if (i.entry.nr == SYS_sendmsg) message(p, x[1]);
                if (i.entry.nr == SYS_sendmmsg) for (unsigned k = 0; k < x[2] && k < 4; k++) message(p, x[1] + k * sizeof(struct mmsghdr));
                if (i.entry.nr == SYS_io_uring_setup) { char path[64], comm[32] = "?"; snprintf(path, sizeof path, "/proc/%d/comm", p); FILE *f = fopen(path, "r"); if (f) { if (fgets(comm, sizeof comm, f)) comm[strcspn(comm, " \n")] = 0; fclose(f); } fprintf(out, "IO_URING %s\n", comm); }
            }
        } else if (sig == SIGTRAP && (st >> 16)) {
        } else if (sig == SIGSTOP && !seen[p]) {
            ptrace(PTRACE_SETOPTIONS, p, 0, (void *)O_ALL);
        } else deliver = sig;
        seen[p] = 1;
        ptrace(PTRACE_SYSCALL, p, 0, (void *)(long)deliver);
    }
}
