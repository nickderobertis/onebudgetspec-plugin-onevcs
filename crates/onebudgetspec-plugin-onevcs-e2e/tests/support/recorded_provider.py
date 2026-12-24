#!/usr/bin/env python3
"""A history provider program giving the answers plugin 0.4.0's gave.

    recorded_provider.py FILE MOMENT [PROGRAM...]

One provider protocol request is read on stdin and answered from FILE, which holds what the
host said at each MOMENT; a saved entry never changes, so its answer is held once for all of
them. With PROGRAM, that program is asked and its answer written to FILE.
"""
import fcntl
import json
import subprocess
import sys
from pathlib import Path


def recorded(file, key, program, request, output):
    """Ask `program`, and hold its answer under `key`; core may ask several at once."""
    run = subprocess.run(program, input=json.dumps(request), capture_output=True, text=True)
    files = {path.name: path.read_text() for path in sorted(output.iterdir())} if output else {}
    answer = {'code': run.returncode, 'stdout': run.stdout, 'stderr': run.stderr, 'files': files}
    with open(file, 'r+') as held:
        fcntl.flock(held, fcntl.LOCK_EX)
        answers = json.load(held)
        answers[key] = answer
        held.seek(0)
        held.truncate()
        held.write(json.dumps(answers, indent=1, sort_keys=True) + '\n')
    return answer


def main(file, moment, *program):
    request = json.load(sys.stdin)
    asked = {name: value for name, value in request.items() if name != 'output'}
    key = json.dumps(asked, sort_keys=True)
    if request['op'] != 'entry':
        key = moment + ' ' + key
    output = Path(request['output']) if 'output' in request else None
    if program:
        answer = recorded(file, key, program, request, output)
    else:
        answer = json.loads(Path(file).read_text()).get(key)
        if answer is None:
            sys.exit('%s holds no answer to %s; if the journey was meant to change, '
                     'run `just record-plugin-0-4-0`' % (file, key))
        for name, text in answer['files'].items():
            (output / name).write_text(text)
    sys.stdout.write(answer['stdout'])
    sys.stderr.write(answer['stderr'])
    sys.exit(answer['code'])


if __name__ == '__main__':
    main(*sys.argv[1:])
