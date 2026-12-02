"""Basic-auth check for the viewer against a scrypt hash; the password itself is never stored."""
import base64
import binascii
import hashlib
import hmac
import json
import secrets
from pathlib import Path


class AuthenticationError(Exception):
    def __init__(self, response_code=403, response_headers=None, response_msg=None):
        self.code = response_code
        self.headers = response_headers or {}
        self.msg = response_msg
        super().__init__(f'{response_code} {response_msg}')


def _hash(password: str, salt_hex: str) -> str:
    return hashlib.scrypt(password.encode(), salt=bytes.fromhex(salt_hex), n=16384, r=8, p=1).hex()


def write_auth_file(path: str, username: str, password: str) -> None:
    salt = secrets.token_hex(16)
    target = Path(path)
    target.parent.mkdir(parents=True, exist_ok=True)
    target.write_text(json.dumps({'username': username, 'salt': salt, 'password_hash': _hash(password, salt)}))
    target.chmod(0o600)


class HubDesktopAuth:
    def __init__(self, src):
        self.settings = json.loads(Path(src).read_text())

    def authenticate(self, headers, target_host=None, target_port=None):
        challenge = {'WWW-Authenticate': 'Basic realm="Inkling Duet", charset="UTF-8"'}
        authorization = headers.get('Authorization', '')
        try:
            if not authorization.startswith('Basic '):
                raise ValueError('Basic authentication required')
            raw = base64.b64decode(authorization[6:], validate=True).decode('utf-8')
            username, password = raw.split(':', 1)
            if len(password) > 1024:
                raise ValueError('Invalid credentials')
            actual = _hash(password, self.settings['salt'])
            if not (hmac.compare_digest(username.encode(), self.settings['username'].encode()) and
                    hmac.compare_digest(actual, self.settings['password_hash'])):
                raise ValueError('Invalid credentials')
        except (ValueError, KeyError, binascii.Error, UnicodeError):
            raise AuthenticationError(response_code=401, response_headers=challenge,
                                      response_msg='Authentication required') from None


if __name__ == '__main__':
    import getpass
    import sys
    path = sys.argv[1]
    user = sys.argv[2] if len(sys.argv) > 2 else 'duet'
    pw = getpass.getpass('Viewer password: ')
    if len(pw) < 8 or pw != getpass.getpass('Again: '):
        raise SystemExit('Passwords must match and be at least 8 characters.')
    write_auth_file(path, user, pw)
    print(f'Saved login for {user!r} to {path}')
