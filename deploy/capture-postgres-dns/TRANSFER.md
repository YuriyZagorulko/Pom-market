# Transfer without ad-hoc dist/ paths

## From Git (recommended)

```bash
# On production prep machine with repo at release commit:
cd /path/to/Pom-market
sha256sum -c deploy/capture-postgres-dns/SHA256SUMS
```

```bash
# Tarball without full repo:
git archive --format=tar.gz -o capture-postgres-dns.tar.gz HEAD deploy/capture-postgres-dns
scp capture-postgres-dns.tar.gz user@capture-host:/tmp/
ssh user@capture-host 'mkdir -p /opt/pom-market-releases && tar xzf /tmp/capture-postgres-dns.tar.gz -C /opt/pom-market-releases'
```

## Verify

```bash
jq -r .git_sha deploy/capture-postgres-dns/MANIFEST.json
sha256sum -c deploy/capture-postgres-dns/SHA256SUMS
```