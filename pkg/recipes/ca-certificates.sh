# Debian's bundle of the CA certificates Mozilla trusts (the host's), where curl,
# gnutls and openssl look for it.
pkg_name=ca-certificates
pkg_version=$(dpkg-query -W -f='${Version}' ca-certificates | sed 's/^[0-9]*://')
pkg_summary="Certificate authorities for TLS (Mozilla's, from Debian)"
pkg_runtime=static
pkg_conffiles="etc/ssl/certs/ca-certificates.crt"
build() {
  mkdir -p etc/ssl/certs
  install -m 644 /etc/ssl/certs/ca-certificates.crt etc/ssl/certs/
}
