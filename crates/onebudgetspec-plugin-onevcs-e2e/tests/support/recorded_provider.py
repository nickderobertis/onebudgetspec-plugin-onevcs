#!/usr/bin/env python3
"""A history provider program giving the answers plugin 0.4.0's gave.

    recorded_provider.py FILE MOMENT [PROGRAM...]

One provider protocol request is read on stdin and answered from FILE, which holds what the
host said at each MOMENT; a saved entry never changes, so its answer is held once for all of
them. With PROGRAM, that program is asked and its answer written to FILE.
"""
import fcntl
import json
import re
import subprocess
import sys
from pathlib import Path

RERECORD = "if the journey was meant to change, run `just record-plugin-0-4-0`"


def text(value):
    return type(value) is str and value != ''


def count(value):
    return type(value) is int and value > 0


def directory(value):
    return text(value) and Path(value).is_dir()


# The protocol's requests: each one's members, those it must hold and those it may. Core writes
# every request the store journey sends here, so one core changed is refused and fails it.
REQUESTS = {
    'workspace': ({'directory': text}, {}),
    'entries': ({'repository': text, 'artifact': text},
                {'after': text, 'revision': text, 'newest': count}),
    'entry': ({'repository': text, 'key': text, 'output': directory}, {}),
    'commits': ({'repository': text, 'base_ref': text},
                {'after': text, 'since': text, 'directory': text}),
}


def read_request(body):
    """The protocol request `body` is; a ValueError says why it is none."""
    request = json.loads(body)
    if type(request) is not dict:
        raise ValueError('it must be an object')
    op = request.get('op')
    if type(op) is not str or op not in REQUESTS:
        raise ValueError('op cannot be ' + json.dumps(op))
    needed, optional = REQUESTS[op]
    checks = {'op': text, **needed, **optional}
    for name in needed:
        if name not in request:
            raise ValueError('%s needs %s' % (op, name))
    for name, value in request.items():
        if name not in checks:
            raise ValueError('%s holds no %s' % (op, name))
        if not checks[name](value):
            raise ValueError('%s cannot be %s' % (name, json.dumps(value)))
    return request


def read_answers(body):
    """The answers `body`, a recorded file, holds; a ValueError says what is wrong with it."""
    answers = json.loads(body)
    if type(answers) is not dict:
        raise ValueError('it must be an object')
    for key, answer in answers.items():
        if type(answer) is not dict or answer.keys() != {'code', 'stdout', 'stderr', 'files'}:
            raise ValueError('%s must hold exactly code, stdout, stderr and files' % key)
        files = answer['files']
        if (type(answer['code']) is not int or type(answer['stdout']) is not str
                or type(answer['stderr']) is not str or type(files) is not dict):
            raise ValueError('%s holds a member of another type' % key)
        for name, held in files.items():
            if not re.fullmatch(r'\w[\w.-]*', name) or type(held) is not str:
                raise ValueError('%s holds a file that is no plain name and its text' % key)
    return answers


def recorded(file, key, program, request, output):
    """Ask `program`, and hold its answer under `key`; core may ask several at once."""
    run = subprocess.run(program, input=json.dumps(request), capture_output=True, text=True)
    files = {path.name: path.read_text() for path in sorted(output.iterdir())} if output else {}
    answer = {'code': run.returncode, 'stdout': run.stdout, 'stderr': run.stderr, 'files': files}
    with open(file, 'r+') as held:
        fcntl.flock(held, fcntl.LOCK_EX)
        answers = read_answers(held.read())
        answers[key] = answer
        held.seek(0)
        held.truncate()
        held.write(json.dumps(answers, indent=1, sort_keys=True) + '\n')
    return answer


def main(file, moment, *program):
    try:
        request = read_request(sys.stdin.read())
    except ValueError as error:
        sys.exit('not a provider protocol request: %s' % error)
    asked = {name: value for name, value in request.items() if name != 'output'}
    key = json.dumps(asked, sort_keys=True)
    if request['op'] != 'entry':
        key = moment + ' ' + key
    output = Path(request['output']) if 'output' in request else None
    if program:
        answer = recorded(file, key, program, request, output)
    else:
        try:
            answer = read_answers(Path(file).read_text()).get(key)
        except (OSError, ValueError) as error:
            sys.exit('%s holds no recorded answers: %s; %s' % (file, error, RERECORD))
        if answer is None:
            sys.exit('%s holds no answer to %s; %s' % (file, key, RERECORD))
        if answer['files'] and output is None:
            sys.exit('%s answers %s with files it has nowhere to put; %s' % (file, key, RERECORD))
        for name, text in answer['files'].items():
            (output / name).write_text(text)
    sys.stdout.write(answer['stdout'])
    sys.stderr.write(answer['stderr'])
    sys.exit(answer['code'])


if __name__ == '__main__':
    if len(sys.argv) < 3:
        sys.exit(__doc__)
    main(*sys.argv[1:])
