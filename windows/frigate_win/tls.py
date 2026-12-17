"""TLS certificate handling for the gateway's external port."""

import datetime
import os
import ssl

from cryptography import x509
from cryptography.hazmat.primitives import hashes, serialization
from cryptography.hazmat.primitives.asymmetric import rsa
from cryptography.x509.oid import NameOID


def certificate_paths(cert_dir: str) -> tuple[str, str]:
    """Return the certificate chain and private key paths.

    The file names match the Let's Encrypt layout used in the container, so a
    certificate obtained elsewhere can be dropped in place.
    """
    return f"{cert_dir}/fullchain.pem", f"{cert_dir}/privkey.pem"


def ensure_certificate(cert_dir: str) -> bool:
    """Create a self signed certificate if none exists. Returns True if created."""
    cert_path, key_path = certificate_paths(cert_dir)

    if os.path.isfile(cert_path) and os.path.isfile(key_path):
        return False

    os.makedirs(cert_dir, exist_ok=True)

    # same subject and lifetime as the openssl command used in the container
    key = rsa.generate_private_key(public_exponent=65537, key_size=4096)
    name = x509.Name(
        [
            x509.NameAttribute(NameOID.ORGANIZATION_NAME, "FRIGATE DEFAULT CERT"),
            x509.NameAttribute(NameOID.COMMON_NAME, "*"),
        ]
    )
    now = datetime.datetime.now(datetime.UTC)
    cert = (
        x509.CertificateBuilder()
        .subject_name(name)
        .issuer_name(name)
        .public_key(key.public_key())
        .serial_number(x509.random_serial_number())
        .not_valid_before(now)
        .not_valid_after(now + datetime.timedelta(days=365))
        .add_extension(x509.BasicConstraints(ca=True, path_length=None), critical=True)
        .sign(key, hashes.SHA256())
    )

    with open(key_path, "wb") as f:
        f.write(
            key.private_bytes(
                encoding=serialization.Encoding.PEM,
                format=serialization.PrivateFormat.PKCS8,
                encryption_algorithm=serialization.NoEncryption(),
            )
        )

    with open(cert_path, "wb") as f:
        f.write(cert.public_bytes(serialization.Encoding.PEM))

    return True


def create_ssl_context(cert_dir: str) -> ssl.SSLContext:
    """Create the server context, matching the Mozilla modern profile nginx uses."""
    cert_path, key_path = certificate_paths(cert_dir)
    context = ssl.SSLContext(ssl.PROTOCOL_TLS_SERVER)
    context.minimum_version = ssl.TLSVersion.TLSv1_3
    # ssl_session_tickets off
    context.options |= ssl.OP_NO_TICKET
    # the gateway speaks HTTP/1.1 only
    context.set_alpn_protocols(["http/1.1"])
    context.load_cert_chain(cert_path, key_path)
    return context


def certificate_mtime(cert_dir: str) -> float:
    """Return the newest modification time of the certificate files."""
    mtime = 0.0

    for path in certificate_paths(cert_dir):
        try:
            mtime = max(mtime, os.path.getmtime(path))
        except OSError:
            pass

    return mtime
