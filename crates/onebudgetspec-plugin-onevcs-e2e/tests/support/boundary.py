#!/usr/bin/env python3
# llmlint: ignore-block[e2e_not_mocked] GitHub is a paid, rate-limited third-party service whose host-side conditions (expiry, outages, pagination) only a stand-in can arrange; this file doubles its HTTP boundary alone, and the executables, git, `gh`, files and sockets are real.
"""The external GitHub HTTP boundary, and the `gh` executable that forwards to it.

`serve ROOT` answers from ROOT/state.json and logs requests to ROOT/requests.jsonl. It is
reached two ways: by the real `gh`, told `GH_HOST=github.localhost` and `HTTP_PROXY` naming
this listener, so every request arrives here in proxy form with its headers, conditional
ones included; and by this file run as `gh` (any arguments but `serve`), which sends one
`gh api` call to BOUNDARY_HOST exactly as `gh` would.

The run listing deliberately answers unfiltered: real onevcs decides what is eligible.
`repos` in the state holds each repository the provider journeys read: its id, its
artifacts newest id first as GitHub's repository-wide listing gives them (`workflow_run`
included), its branches' commits newest first, the downloads that answer 410, and whether
every request about it is refused. A listing's first page carries an `ETag`, and a request
naming it in `If-None-Match` is answered 304, which GitHub does not charge for; an archive's
bytes are served from `/objects/`, a redirect GitHub does not charge for and this log does
not record.
"""
# llmlint: ignore-end[e2e_not_mocked]
import hashlib
import http.server
import json
import os
from pathlib import Path
import re
import sys
import urllib.error
import urllib.parse
import urllib.request

# The author shape GitHub was recorded answering; see the plugin crate's AGENTS.md.
WIRE = Path(__file__).resolve().parents[3] / 'onebudgetspec-plugin-onevcs/tests/fixtures/github-wire.json'
API = 'https://api.github.com'


def positive(value):
    return type(value) is int and value > 0


def text(value):
    return type(value) is str and value != ''


# llmlint: ignore-block[tests_mirror_real_usage] GitHub is a paid, rate-limited third-party service these journeys double, and what befalls a repository on its side (expiry, deletion, lost or damaged downloads, outages, pagination) no interface of the plugin can produce; only the stand-in's setup can arrange it, and each journey still drives the installed executable and asserts on what it answers.
# A journey arranges what no upload does by `POST /setup/WHAT`, which neither `gh` sends nor
# the log records: see `arrange`.
#
# What each `POST /setup/WHAT` body holds beside its `repository`: every field, and its check.
SETUPS = {
    'pages': {'size': positive},
    'delete': {'artifact': positive},
    'expire': {'artifact': positive},
    'lose': {'artifact': positive},
    'damage': {'artifact': positive,
               'bytes': lambda value: type(value) is str and re.fullmatch(r'([0-9a-f]{2})*', value)},
    'outage': {'name': text, 'status': lambda value: type(value) is int and 400 <= value <= 599},
    'recover': {},
}


def setup_request(what, body, repositories):
    """The fields `body` asks setup `what` for; a ValueError says what is wrong with it."""
    asked = json.loads(body)
    if type(asked) is not dict:
        raise ValueError('the body must be an object')
    checks = {'repository': lambda value: type(value) is str and value in repositories, **SETUPS[what]}
    if asked.keys() != checks.keys():
        raise ValueError('the body must hold exactly ' + ', '.join(checks))
    for field, valid in checks.items():
        if not valid(asked[field]):
            raise ValueError('%s cannot be %s' % (field, json.dumps(asked[field])))
    return asked
# llmlint: ignore-end[tests_mirror_real_usage]


def serve(root):
    class Host(http.server.BaseHTTPRequestHandler):
        def log_message(self, *args):
            pass

        do_GET = do_POST = do_PATCH = lambda self: self.answer()

        def reply(self, status, body, headers=()):
            self.record(status)
            self.send_response(status)
            for name, value in headers:
                self.send_header(name, value)
            self.send_header('Content-Length', str(len(body)))
            self.end_headers()
            self.wfile.write(body)

        def record(self, status):
            """Log a routed request once, before its answer: a client that has the answer may
            have the log read at once."""
            if self.recorded:
                return
            self.recorded = True
            entry = {'method': self.command, 'path': self.path, 'status': status}
            with (root / 'requests.jsonl').open('a') as log:
                log.write(json.dumps(entry) + '\n')

        def answer(self):
            self.recorded = True
            # The real `gh` asks through this listener as a proxy: an absolute URL.
            self.path = re.sub(r'^https?://[^/]+', '', self.path)
            body = self.rfile.read(int(self.headers.get('Content-Length', 0)))
            # llmlint: ignore-block[tests_mirror_real_usage] Setup arranges what only GitHub's own side can do to the doubled third-party host; see `SETUPS`.
            if self.command == 'POST' and self.path.startswith('/setup/'):
                return self.arrange(root, self.path.removeprefix('/setup/'), body)
            # llmlint: ignore-end[tests_mirror_real_usage]
            payload = json.loads(body) if body else {}
            state = json.loads((root / 'state.json').read_text())
            objects = re.fullmatch(r'/objects/(\d+)', self.path)
            if objects:
                damaged = root / 'archives' / (objects[1] + '.damaged')
                kept = root / 'archives' / (objects[1] + '.zip')
                return self.reply(200, (damaged if damaged.exists() else kept).read_bytes())
            self.recorded = False
            try:
                self.route(root, state, payload)
            finally:
                self.record(None)

        # llmlint: ignore-block[tests_mirror_real_usage] Setup arranges what only GitHub's own side can do to the doubled third-party host; see `SETUPS`.
        def arrange(self, root, what, body):
            """What befalls a repository on GitHub's side, for a journey to arrange:

            `pages` lists `size` artifacts a page; `delete` drops an artifact from its listing
            and its download; `expire` lists it as expired and drops its download; `lose` fails
            its download alone; `damage` serves `bytes` (hex) for it; `outage` answers `status`
            to the listing of `name`; `recover` ends every loss, damage and outage. A body
            `SETUPS` does not describe is answered 400 and arranges nothing.
            """
            if what not in SETUPS:
                return self.fail(404, 'no setup ' + what)
            state = json.loads((root / 'state.json').read_text())
            try:
                asked = setup_request(what, body, {'owner/repo', *state.get('repos', {})})
            except ValueError as error:
                return self.fail(400, 'setup %s: %s' % (what, error))
            own = state.get('repos', {}).get(asked['repository'])
            held = state if own is None else own
            listings = list(state.get('named', {}).values()) if own is None else [own['artifacts']]
            number = asked.get('artifact')
            if what == 'pages':
                held['page_size'] = asked['size']
            elif what == 'delete':
                for listed in listings:
                    listed[:] = [entry for entry in listed if entry['id'] != number]
                held.setdefault('gone', []).append(number)
            elif what == 'expire':
                for entry in (entry for listed in listings for entry in listed):
                    entry['expired'] = entry['expired'] or entry['id'] == number
                held.setdefault('gone', []).append(number)
            elif what == 'lose':
                held.setdefault('lost', []).append(number)
            elif what == 'damage':
                (root / 'archives' / ('%d.damaged' % number)).write_bytes(bytes.fromhex(asked['bytes']))
            elif what == 'outage':
                held.setdefault('named_status', {})[asked['name']] = asked['status']
            else:
                held.pop('lost', None)
                held.pop('named_status', None)
                for damaged in (root / 'archives').glob('*.damaged'):
                    damaged.unlink()
            (root / 'state.json').write_text(json.dumps(state))
            self.reply(200, b'{}')
        # llmlint: ignore-end[tests_mirror_real_usage]

        def route(self, root, state, payload):
            if self.headers.get('Authorization', '') in ('', 'Bearer ', 'token '):
                return self.fail(401, 'Bad credentials')
            if self.path == '/graphql':
                return self.graphql(state, payload)
            if self.command in ('POST', 'PATCH'):
                return self.write_comment(root, state, payload)
            path, _, query = self.path.partition('?')
            named = re.fullmatch(r'/repos/([^/]+/[^/]+)/(.*)', path)
            if named and named[1] in state.get('repos', {}):
                return self.read_repository(named[1], state['repos'][named[1]], named[2],
                                            urllib.parse.parse_qs(query))
            return self.read_actions(state)

        def fail(self, status, message):
            self.reply(status, json.dumps({'message': message}).encode(),
                       [('Content-Type', 'application/json; charset=utf-8')])

        def graphql(self, state, payload):
            if 'read_status' in state:
                return self.fail(state['read_status'], 'read refused')
            variables = payload['variables']
            person = json.loads(WIRE.read_text())['person_comment']['author']
            nodes = [dict(id=c['node_id'], databaseId=c['id'], url=c['html_url'], body=c['body'],
                          author={**person, 'login': c['author']}) for c in state['comments']]
            self.reply(200, json.dumps({'data': {'viewer': {'login': 'viewer'}, 'repository': {
                'pullRequest': {'headRefOid': state['head'], 'comments': {
                    'nodes': nodes, 'pageInfo': {'hasNextPage': False, 'endCursor': None}}}}}}
                ).encode() if variables['number'] == 1 else b'{}')

        def write_comment(self, root, state, payload):
            if 'write_status' in state:
                return self.fail(state['write_status'], 'Resource not accessible by integration')
            if self.command == 'POST':
                number = 100 + len(state['comments'])
                comment = dict(id=number, node_id='owned-%d' % number, author='viewer',
                               html_url='https://github.com/owner/repo/pull/1#issuecomment-%d' % number)
                state['comments'].append(comment)
            else:
                comment = next(c for c in state['comments'] if str(c['id']) == self.path.split('/')[-1])
            comment['body'] = payload['body']
            (root / 'state.json').write_text(json.dumps(state))
            self.reply(200, json.dumps(comment).encode())

        def read_repository(self, slug, repo, rest, query):
            if repo.get('refuse'):
                return self.fail(401, 'Bad credentials')
            if rest == 'actions/artifacts':
                name = query.get('name', [None])[0]
                listed = [a for a in repo.get('artifacts', []) if a['name'] == name]
                return self.page(slug, rest, query, listed, repo.get('page_size'))
            if rest == 'commits':
                commits = repo.get('commits', {}).get(query['sha'][0], [])
                since = query.get('since', [None])[0]
                if since:
                    commits = [c for c in commits if c['commit']['committer']['date'] >= since]
                return self.page(slug, rest, query, commits, repo.get('page_size'))
            archive = re.fullmatch(r'actions/artifacts/(\d+)/zip', rest)
            if archive and int(archive[1]) in repo.get('gone', []) + repo.get('lost', []):
                return self.fail(410, 'Artifact has expired')
            if archive:
                return self.reply(302, b'', [('Location', '/objects/' + archive[1])])
            self.fail(404, 'Not Found')

        def page(self, slug, rest, query, items, page_size):
            size = page_size or int(query.get('per_page', ['30'])[0])
            number = int(query.get('page', ['1'])[0])
            data = json.dumps(items[(number - 1) * size:number * size]
                              if rest == 'commits' else
                              {'total_count': len(items),
                               'artifacts': items[(number - 1) * size:number * size]}).encode()
            etag = 'W/"%s"' % hashlib.sha256(data).hexdigest()
            asked = self.headers.get('If-None-Match')
            if asked is not None and asked.removeprefix('W/') == etag.removeprefix('W/'):
                return self.reply(304, b'', [('ETag', etag)])
            headers = [('ETag', etag), ('Content-Type', 'application/json; charset=utf-8')]
            if number * size < len(items):
                kept = {k: v[0] for k, v in query.items() if k != 'page'}
                kept['page'] = str(number + 1)
                headers.append(('Link', '<%s/repos/%s/%s?%s>; rel="next"'
                                % (API, slug, rest, urllib.parse.urlencode(kept))))
            self.reply(200, data, headers)

        def read_actions(self, state):
            path = self.path.split('?')[0]
            if '/workflows/' in path:
                return self.reply(200, json.dumps({'workflow_runs': state['runs']}).encode())
            if path == '/repos/owner/repo/actions/artifacts':
                query = urllib.parse.parse_qs(self.path.partition('?')[2])
                name = query['name'][0]
                if name in state.get('named_status', {}):
                    return self.fail(state['named_status'][name], 'artifact listing failed')
                return self.page('owner/repo', 'actions/artifacts', query,
                                 self.named(state, name), state.get('page_size'))
            listed = re.fullmatch(r'/repos/owner/repo/actions/runs/(\d+)/artifacts', path)
            if listed and 'list_status' in state:
                return self.fail(state['list_status'], 'artifact listing failed')
            if listed and listed[1] in state.get('artifact_pages', {}):
                return self.artifact_page(state['artifact_pages'][listed[1]])
            if listed:
                artifacts = state['artifacts'].get(listed[1], [])
                return self.reply(200, json.dumps({'artifacts': artifacts}).encode())
            archive = re.fullmatch(r'/repos/owner/repo/actions/artifacts/(\d+)/zip', path)
            if archive and int(archive[1]) in state.get('gone', []) + state.get('lost', []):
                return self.fail(410, 'Artifact has expired')
            if archive:
                return self.reply(302, b'', [('Location', '/objects/' + archive[1])])
            self.fail(404, 'Not Found')

        def named(self, state, name):
            """The repository-wide listing: what a journey saved by name, and every artifact
            attached to a run, with that run's facts, newest id first as GitHub lists them."""
            listed = list(state.get('named', {}).get(name, []))
            for run in state['runs']:
                for artifact in state['artifacts'].get(str(run['id']), []):
                    if artifact['name'] == name:
                        listed.append({**artifact, 'created_at': run['created_at'],
                                       'expires_at': None, 'workflow_run': {
                                           'id': run['id'], 'repository_id': 4242,
                                           'head_repository_id': 4242,
                                           'head_branch': run['head_branch'],
                                           'head_sha': run['head_sha']}})
            return sorted(listed, key=lambda artifact: -artifact['id'])

        def artifact_page(self, pages):
            found = re.search(r'[?&]page=(\d+)', self.path)
            number = int(found[1]) if found else 1
            page = pages[number - 1]
            if isinstance(page, int):
                return self.fail(page, 'artifact page failed')
            headers = []
            if number < len(pages):
                base = self.path.split('?')[0]
                headers.append(('Link', '<https://api.github.com%s?per_page=100&page=%d>; rel="next"'
                                % (base, number + 1)))
            self.reply(200, json.dumps({'artifacts': page}).encode(), headers)

    # llmlint: ignore-block[e2e_not_mocked] GitHub is a paid, rate-limited third-party service whose host-side conditions (expiry, outages, pagination) only a stand-in can arrange; this real loopback server is that stand-in.
    server = http.server.ThreadingHTTPServer(('127.0.0.1', 0), Host)
    (root / 'port.ready').write_text(str(server.server_port) + '\n')
    (root / 'port.ready').replace(root / 'port')
    server.serve_forever()
    # llmlint: ignore-end[e2e_not_mocked]


def gh(args):
    assert args.pop(0) == 'api', args
    include = '--include' in args
    method = 'GET'
    fields = {}
    headers = {'Authorization': 'Bearer ' + os.environ.get('GH_TOKEN', '')}
    path = None
    while args:
        arg = args.pop(0)
        if arg == '--method':
            method = args.pop(0)
        elif arg in ('-f', '-F'):
            key, value = args.pop(0).split('=', 1)
            fields[key] = int(value) if arg == '-F' else value
        elif arg == '-H':
            name, value = args.pop(0).split(':', 1)
            headers[name.strip()] = value.strip()
        elif arg != '--include':
            path = arg
    path = path.removeprefix(API + '/')
    if path == 'graphql':
        method = 'POST'
        fields = {'query': fields.pop('query'), 'variables': fields}
    request = urllib.request.Request(
        os.environ['BOUNDARY_HOST'] + '/' + path,
        data=json.dumps(fields).encode() if fields else None,
        headers=headers,
        method=method)
    try:
        response = urllib.request.urlopen(request)
    except urllib.error.HTTPError as error:
        response = error
    data = response.read()
    if include:
        head = ['HTTP/1.1 %d Host' % response.status] + ['%s: %s' % h for h in response.headers.items()]
        sys.stdout.buffer.write(('\r\n'.join(head) + '\r\n\r\n').encode())
        sys.stdout.buffer.write(data)
    elif response.status < 400:
        sys.stdout.buffer.write(data)
    if response.status >= 400:
        sys.stderr.write('HTTP %d: %s\n' % (response.status, data.decode()))
        sys.exit(1)


if sys.argv[1:2] == ['serve']:
    serve(Path(sys.argv[2]))
else:
    gh(sys.argv[1:])
