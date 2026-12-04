# Test fixtures

`cf-access-*-key.pem` are RSA keys made only for `tests/cf_access.rs`: one
stands in for Cloudflare Access's signing key (its public half is
`cf-access-test-jwks.json`), the other signs tokens that must be refused.
They protect nothing.
