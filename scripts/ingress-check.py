#!/usr/bin/env python3
"""Check that AI apps and callbacks reach a running Bilibi; no unit-test runner.

Run it from a computer outside the server's network, so requests pass the same
firewall, identity proxy or CDN as an AI app's. It signs in to nothing and
changes nothing.

ORIGIN is the exact `APP_ORIGIN`. Each address a program calls is asked as
several kinds of program, because a browser check refuses some and not others.
Only an answer Bilibi itself gives passes, so a refusal in front of Bilibi is
named as one. It also checks that the OAuth issuer, the protected resource and
the `iss` response parameter agree.

`--public` is the public site's address, to check `/webhooks/`. `--callback-url`
(the redirect an authorization response sent to the client, without its `code`)
also requires the matching `iss`.
"""
import argparse
import http.client
import json
import sys
import urllib.error
import urllib.parse
import urllib.request

# Program names a browser check treats differently. Cloudflare's Browser
# Integrity Check refuses Python's built-in client and admits the others.
CLIENTS = ('Claude-User', 'codex-cli', 'python-httpx/0.28', 'Python-urllib/3.12')
MAX_BYTES = 65536
HELLO = {'jsonrpc': '2.0', 'id': 1, 'method': 'tools/call', 'params': {'name': 'hello', 'arguments': {}}}


class Unredirected(urllib.request.HTTPRedirectHandler):
    """A redirect is an answer to report: an identity proxy sends one to its sign-in."""

    def redirect_request(self, *args, **kwargs):
        return None


OPENER = urllib.request.build_opener(Unredirected)


def ask(url, client, body=None):
    """(status, server, location, JSON object or None) for one request."""
    headers = {'User-Agent': client, 'Accept': 'application/json, text/event-stream'}
    if body is not None:
        headers['Content-Type'] = 'application/json'
        body = json.dumps(body).encode()
    try:
        response = OPENER.open(urllib.request.Request(url, body, headers), timeout=15)
    except urllib.error.HTTPError as refused:
        response = refused
    with response:
        try:
            answer = json.loads(response.read(MAX_BYTES))
        except ValueError:
            answer = None
        return (response.status, response.headers.get('Server') or 'an unnamed server',
                response.headers.get('Location'), answer if isinstance(answer, dict) else None)


def refusal(error):
    return lambda answer: answer.get('error') == error


def addresses(origin, public):
    """(name, URL, JSON body to post or None, whether the answer is Bilibi's own)."""
    yield 'Health check at /health', f'{origin}/health', None, lambda a: a.get('status') in ('ok', 'unavailable')
    yield 'AI app discovery', f'{origin}/.well-known/oauth-authorization-server', None, lambda a: 'issuer' in a
    yield 'AI app sign-in', f'{origin}/oauth/token', {}, refusal('invalid_request')
    yield 'AI app requests at /mcp', f'{origin}/mcp', HELLO, refusal('invalid_token')
    yield 'AI app requests at /api/v1', f'{origin}/api/v1/hello', None, refusal('invalid_token')
    if public:
        # `unknown` is never a connector's name, so this reaches no connector.
        yield 'Callbacks at /webhooks', f'{public}/webhooks/unknown', None, refusal('delivery_refused')


def problem(url, body, is_ours, client):
    try:
        status, server, location, answer = ask(url, client, body)
    except (OSError, http.client.HTTPException) as failure:
        return f'no answer: {getattr(failure, "reason", failure)}'
    if answer is not None and is_ours(answer):
        return None
    if answer is not None and answer.get('error') == 'rate_limited':
        return 'Bilibi is limiting this sender. Wait a minute and run the check again'
    if answer is not None and isinstance(answer.get('error'), str):
        return f'Bilibi answered {answer["error"]!r} (HTTP {status}), which this check does not expect'
    if location:
        host = urllib.parse.urlsplit(urllib.parse.urljoin(url, location)).netloc
        return f'redirected to {host} before Bilibi answered (HTTP {status} from {server})'
    return f'refused before it reached Bilibi (HTTP {status} from {server})'


def ingress(origin, public):
    failures = []
    for name, url, body, is_ours in addresses(origin, public):
        found = {}
        for client in CLIENTS:
            why = problem(url, body, is_ours, client)
            if why:
                found.setdefault(why, []).append(client)
        for why, clients in found.items():
            who = '' if len(clients) == len(CLIENTS) else f' for {", ".join(clients)}'
            failures.append(f'{name}{who}: {why}')
        if not found:
            print(f'OK   {name}')
    return failures


def issuer(origin, callback_url):
    # As a client the check above found admitted, so an edge refusal is not
    # reported a second time as a metadata error.
    server = resource = None
    for client in CLIENTS:
        try:
            server = ask(f'{origin}/.well-known/oauth-authorization-server', client)[3]
            resource = ask(f'{origin}/.well-known/oauth-protected-resource/mcp', client)[3]
        except (OSError, http.client.HTTPException):
            continue
        if server and resource:
            break
    else:
        return []  # Reported as a failed discovery above.
    failures = []
    if server.get('issuer') != origin:
        failures.append(f"issuer {server.get('issuer')!r} is not {origin!r}")
    if resource.get('authorization_servers') != [server.get('issuer')]:
        failures.append(f"protected resource names {resource.get('authorization_servers')!r}, not the issuer")
    if server.get('authorization_response_iss_parameter_supported') is not True:
        failures.append('iss response parameter is not advertised')
    if callback_url:
        query = urllib.parse.parse_qs(urllib.parse.urlparse(callback_url).query)
        if query.get('iss') != [server.get('issuer')]:
            failures.append(f"callback iss {query.get('iss')!r} does not match the issuer")
    if not failures:
        print('OK   OAuth issuer, protected resource and iss agree')
    return failures


def main():
    parser = argparse.ArgumentParser(description=__doc__, formatter_class=argparse.RawDescriptionHelpFormatter)
    parser.add_argument('origin', help='The exact APP_ORIGIN, such as https://bilibi.example.com')
    parser.add_argument('--public', help="The public site's address, such as https://shop.example.com")
    parser.add_argument('--callback-url', help='A real authorization response redirect to check for the matching iss.')
    args = parser.parse_args()
    for address in filter(None, (args.origin, args.public)):
        if urllib.parse.urlsplit(address).scheme not in ('http', 'https'):
            parser.error(f'{address} needs its https://')
    origin = args.origin.rstrip('/')
    blocked = ingress(origin, args.public and args.public.rstrip('/'))
    failures = blocked + issuer(origin, args.callback_url)
    for failure in failures:
        print(f'FAIL {failure}', file=sys.stderr)
    if any('before' in failure for failure in blocked):
        print('Next: docs/server-install.md, "A firewall, identity proxy or CDN in front of Bilibi"', file=sys.stderr)
    sys.exit(bool(failures))


if __name__ == '__main__':
    main()
