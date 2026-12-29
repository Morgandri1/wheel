"""One egress case: run an adapter with placeholders only, under conntrace."""
import collections, json, os, subprocess, sys, tempfile, time
import acp
KIT = os.path.dirname(os.path.abspath(__file__))
CA = KIT + "/ca.pem"

def proxy():
    d = tempfile.mkdtemp(prefix="eg-", dir=KIT)
    env = {**os.environ, "SPIKE_MARKS": MARKS}
    p = subprocess.Popen([sys.executable, "-I", KIT + "/proxy.py", "--log", d + "/log", "--port-file", d + "/port", "--mitm", "--direct-status", "401"], env=env)
    while not (os.path.exists(d + "/port") and open(d + "/port").read()): time.sleep(.05)
    return p, int(open(d + "/port").read()), d

MARKS = "placeholder"

def run(name, binary, make_env, files, forced, linger):
    px, port, d = proxy()
    home = tempfile.mkdtemp(prefix="h-", dir=KIT)
    for x in ("cfg", "work"): os.mkdir(f"{home}/{x}")
    base = f"http://127.0.0.1:{port}/s3cretpath"
    for n, c in files.items(): open(f"{home}/cfg/{n}", "w").write(c.replace("{base}", base))
    env = {"PATH": os.environ["PATH"], "HOME": home, "IS_SANDBOX": "1", "UV_USE_IO_URING": "0", **make_env(home + "/cfg", base)}
    if forced:  # every HTTPS destination is intercepted, decoded and answered 401
        url = f"http://127.0.0.1:{port}"
        env.update(HTTP_PROXY=url, HTTPS_PROXY=url, NO_PROXY="127.0.0.1,localhost", NODE_EXTRA_CA_CERTS=CA, SSL_CERT_FILE=CA, CODEX_CA_CERTIFICATE=CA)
    r = acp.run(binary, env, home + "/work", linger=linger, timeout=90, trace=(KIT + "/conntrace", d + "/trace"))
    px.kill(); px.wait()
    print(f"== {name} [{'proxy-intercept' if forced else 'natural'}] stop={r.get('stop')} exit={r.get('exit')} error={json.dumps(r.get('error'))[:120] if r.get('error') else None}")
    rows, connects, tools = collections.Counter(), collections.Counter(), []
    for line in open(d + "/log") if os.path.exists(d + "/log") else []:
        e = json.loads(line)
        if "tools_requested" in e: tools += e["tools_requested"]; continue
        if "egress" in e:
            if e["egress"] != "CONNECT": rows[f"{e['egress']} {e['target']}"] += 1
            else: connects[e["target"]] += 1
            continue
        h = e["headers"]
        cred = ",".join(e["credential_in"]) or "no"
        rows[f"{'DIRECT ' + e['via'] if 'via' in e else 'BASE'} {e['method']} {e['path']} cred={cred}"] += 1
    if tools: print("   tools exercised:", tools)
    for k, v in sorted(rows.items()): print(f"   {v}x {k}")
    if connects: print("   CONNECT via proxy:", dict(connects))
    dns, net = collections.Counter(), collections.Counter()
    for line in open(d + "/trace") if os.path.exists(d + "/trace") else []:
        parts = line.split()
        if parts[0] == "DNS": dns[parts[1] if len(parts) > 1 else "?"] += 1
        elif parts[0] == "IO_URING": net[f"io_uring_setup by {parts[1:]}"] += 1
        elif not (parts[1].startswith("127.") or parts[1] in ("::1", "0.0.0.0", "::", "::ffff:127.0.0.1")) and parts[2] != "53" and parts[0] != "CONNECT-udp":
            net[f"{parts[0]} {parts[1]}:{parts[2]}"] += 1
    print("   TCP peers sampled from /proc/net:", r["remote_peers"] or "none")
    print("   DNS names:", dict(dns) or "none")
    print("   non-loopback connections:", dict(net) or "none", flush=True)
