# Test fixtures

`oidc-test-key.pem` and `oidc-other-key.pem` are RSA keys made for the
tests only (`openssl genpkey -algorithm RSA -pkeyopt rsa_keygen_bits:2048`).
The tests sign stand-in GitHub Actions OIDC tokens with them and serve the
public half as a JWKS from a mock issuer. They guard nothing: never use
them for anything else.
