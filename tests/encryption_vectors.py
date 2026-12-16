# /// script
# requires-python = ">=3.10"
# dependencies = ["cryptography>=45"]
# ///
"""Independent KELIVENC vectors following Chevey339/kelivo v1.3.9 backup_encryption.dart."""

import hashlib
import json
from pathlib import Path

from cryptography.hazmat.primitives.ciphers.aead import AESGCM, ChaCha20Poly1305
from cryptography.hazmat.primitives.kdf.argon2 import Argon2id


CHUNK = 1 << 20


def vector(version: int, size: int) -> dict:
    password = 'synthetic-向量'.encode()
    salt = bytes(range(16))
    prefix = bytes(range(16, 24))
    header = b'KELIVENC' + bytes([version]) + salt + prefix + size.to_bytes(8, 'big')
    if version == 2:
        key = hashlib.pbkdf2_hmac('sha256', password, salt, 600000, 32)
    else:
        key = Argon2id(salt=salt, length=32, iterations=2, lanes=1, memory_cost=19 * 1024).derive(password)
    cipher = (ChaCha20Poly1305 if version == 4 else AESGCM)(key)
    digest = hashlib.sha256(header)
    tags = []
    for start in range(0, max(size, 1), CHUNK):
        index = (start // CHUNK).to_bytes(4, 'big')
        plain = b'Z' * min(CHUNK, size - start)
        block = cipher.encrypt(prefix + index, plain, header + index)
        assert cipher.decrypt(prefix + index, block, header + index) == plain
        digest.update(block)
        tags.append(block[-16:].hex())
    return dict(version=version, size=size, header=header.hex(), tags=tags, sha256=digest.hexdigest())


if __name__ == '__main__':
    output = Path(__file__).parent / 'conformance' / 'kelivenc.json'
    output.parent.mkdir(exist_ok=True)
    data = [vector(version, size) for version in (2, 3, 4) for size in (0, CHUNK + 7)]
    output.write_text(json.dumps(data, indent=2) + '\n', encoding='utf-8')
