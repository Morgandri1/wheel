Throwaway scripts for `../task31-provider-proxy.md`. Not product code.

Interception (capture mode only) needs a one-day certificate, never committed. In this directory:

    openssl req -x509 -newkey rsa:2048 -nodes -days 1 -subj /CN=spike-ca -keyout ca.key -out ca.pem
    openssl req -newkey rsa:2048 -nodes -subj /CN=spike -keyout leaf.key -out leaf.csr
    printf 'subjectAltName=DNS:api.anthropic.com,DNS:api.openai.com,DNS:chatgpt.com,DNS:auth.openai.com,DNS:platform.claude.com\n' > ext
    openssl x509 -req -in leaf.csr -CA ca.pem -CAkey ca.key -CAcreateserial -days 1 -extfile ext -out leaf.pem

The egress runs (`eg_*.py`) use placeholders only. Build the tracer first:
`gcc -O1 -o conntrace conntrace.c`.

`run_claude_real.py` and `gh_cases.py` use real credentials wired to the running node; run them only
with authority to do so. Delete the certificate files afterwards.
