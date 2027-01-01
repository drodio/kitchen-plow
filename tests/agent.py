#!/usr/bin/env python3
"""A deterministic agent for exercising the real supervisor and hook CLI. It reads its mailbox as
kitchen's delivery mod does."""
import json
import os
from pathlib import Path
import re
import subprocess
import sys
import time
import threading
import uuid

if sys.argv[1:3] == ['auth', 'status']:
    # As Claude does, it names who is signed in only for a login kept in its folder.
    folder = Path(os.environ.get('CLAUDE_CONFIG_DIR') or Path.home() / '.claude')
    if os.environ.get('CLAUDE_CODE_OAUTH_TOKEN'):
        status = dict(loggedIn=True, authMethod='oauth_token')
    elif (folder / 'signed-out').exists():
        status = dict(loggedIn=False, authMethod='none')
    else:
        who = folder / 'signed-in-as'
        email = who.read_text() if who.exists() else 'you@example.com'
        status = dict(loggedIn=True, authMethod='claude.ai', email=email, orgId='org-1')
    print(json.dumps(status, indent=2))
    sys.exit(0 if status['loggedIn'] else 1)

# A resumed Claude can run as a copy of itself, with the process it was started as waiting for it.
if '--resume' in sys.argv and (Path(os.environ['KITCHEN_HOME']) / 'copies-itself').exists():
    copy = os.fork()
    if copy:
        os.waitpid(copy, 0)
        os._exit(0)

home = Path(os.environ['KITCHEN_INSTANCE'])
# The fixture owns these processes even if its supervisor dies before teardown.
fixture = Path(os.environ['KITCHEN_HOME'])
def watch_fixture():
    while fixture.is_dir():
        time.sleep(0.05)
    os._exit(0)
threading.Thread(target=watch_fixture, daemon=True).start()

execution = os.environ['KITCHEN_EXECUTION']
session = sys.argv[sys.argv.index("--resume") + 1] if "--resume" in sys.argv else execution
if "--resume" in sys.argv and (home / "exit-resume").exists():
    sys.exit(1)
if "--resume" in sys.argv and os.environ.get("PROFILE_SENTINEL") == "wrong-session":
    session = "wrong-session"
# As Claude does with a copy of a conversation: it gets a new id, the hook says so, and its file is
# written at the first prompt.
copied = "--resume" in sys.argv and (fixture / 'copy-session').exists()
if copied:
    session = str(uuid.uuid4())
if session == "missing-session":
    sys.exit(1)
name = os.environ['KITCHEN_AGENT']
if name == 'sous' and sys.argv[1:2] != ['resume'] and (fixture / 'exit-start').exists():
    sys.exit(1)
root = home / 'agents' / execution
# Renamed into place, so a test never reads it half written.
(root / 'pid.new').write_text(str(os.getpid()))
(root / 'pid.new').rename(root / f'{name}-pid')
# A test looks for this file: no agent may ever have two processes.
for other in home.glob(f'agents/*/{name}-pid'):
    try:
        pid = int(other.read_text())
        if pid != os.getpid():
            os.kill(pid, 0)
            (fixture / f'two-{name}').touch()
    except (ValueError, ProcessLookupError):
        pass
if name == 'sous':
    if "--resume" in sys.argv and (fixture / 'other-session').exists():
        session = str(uuid.uuid4())
    if (fixture / 'exit-after').exists():
        threading.Timer(float((fixture / 'exit-after').read_text()), os._exit, [1]).start()
if sys.argv[1:2] == ['resume']:
    # A real Codex UI takes a moment to start before it opens its thread.
    time.sleep(0.3)
(root / 'launch-args.json').write_text(json.dumps(sys.argv[1:]))
launch_env = {k:os.environ.get(k) for k in ['CLAUDE_CODE_CHILD_SESSION','CLAUDE_CODE_PARENT_SESSION_ID','CLAUDE_CODE_MAX_OUTPUT_TOKENS','PROFILE_SENTINEL','CLAUDE_CODE_OAUTH_TOKEN','CLAUDE_CODE_OAUTH_REFRESH_TOKEN','CLAUDE_CODE_USE_BEDROCK','CLAUDE_CONFIG_DIR','ANTHROPIC_API_KEY','ANTHROPIC_BASE_URL','AWS_ACCESS_KEY_ID','CODEX_HOME','OPENAI_API_KEY','CODEX_API_KEY','KITCHEN_DEFAULT_CODEX_HOME']}
launch_env['rex'] = sorted(k for k in os.environ if k.startswith(('REX_', 'OSC7577_', 'TERM_PROGRAM')))
(root / 'launch-env.new').write_text(json.dumps(launch_env))
(root / 'launch-env.new').rename(root / 'launch-env.json')
if sys.argv[1:2] == ['resume']:
    # A test can hold the window's check-in until it removes this file.
    while (fixture / 'slow-window').exists():
        time.sleep(0.05)
    # Opening the thread is what makes the mock app server report the UI's check-in.
    control = Path(os.environ.get('CODEX_HOME', '')) / 'app-server-control'
    (control if control.is_dir() else fixture).joinpath(f'codex-ui-{sys.argv[2]}').touch()
    while True:
        time.sleep(1)

import signal
def leave_a_late_copy():
    # Claude can start its copy just as it is stopped, and that copy can outlast a request to stop.
    signal.signal(signal.SIGTERM, signal.SIG_IGN)
    copy = os.fork()
    if copy:
        (root / f'{name}-pid').write_text(str(copy))
        return
    while fixture.is_dir():
        time.sleep(0.05)
    os._exit(0)
def stop(*_):
    if (fixture / 'copies-late').exists():
        leave_a_late_copy()
    # A test can make this agent take a moment to exit, as Claude does.
    slow = home / 'slow-exit'
    if slow.exists():
        wait = slow.read_text()
        if wait == 'until removed':
            while slow.exists():
                time.sleep(0.05)
        else:
            time.sleep(float(wait or 1))
        (root / 'exited').touch()
    # Not sys.exit: a signal can land in a destructor, where Python only prints its exception.
    os._exit(0)
signal.signal(signal.SIGTERM, stop)
def interrupted(*_):
    # Claude takes Ctrl-C as input; a test counts how many reach it.
    with (root / 'interrupts').open('a') as f:
        f.write('.')
signal.signal(signal.SIGINT, interrupted)
mailbox = root / 'mailbox'
binary = str(home / 'bin/kitchen')

def hook(event, **fields):
    payload = dict(session_id=session, hook_event_name=event, **fields)
    subprocess.run([binary, 'hook', '--marker'], input=json.dumps(payload), text=True, check=True,
                   env=dict(os.environ, CLAUDE_CODE_CHILD_SESSION='1'))

transcript = root / 'saved-transcript.jsonl'
if copied:
    hook('SessionStart', transcript_path=str(transcript), source='fork')
else:
    transcript.touch()
    hook('SessionStart', transcript_path=str(transcript))
# A test can hold the check-in, as Claude's first-run screens do, until it removes this file; the
# second is for one agent.
while (fixture / 'first-run').exists() or (fixture / f'first-run-{name}').exists():
    time.sleep(0.05)
(mailbox / 'ready').write_text('test')
def deliveries():
    while True:
        # A test can delete the mailbox at any moment, to stand for a session from before the mod.
        try:
            names = {p.name for p in mailbox.iterdir()}
        except FileNotFoundError:
            names = set()
        for name in sorted(names):
            if name.endswith('.json') and name[:-5] + '.claimed' not in names:
                claimed = mailbox / (name[:-5] + '.claimed')
                try:
                    (mailbox / name).rename(claimed)
                except FileNotFoundError:
                    continue
                yield name[:-5], json.loads(claimed.read_text())
                break
        else:
            time.sleep(0.02)
for key, delivery in deliveries():
    text = delivery['text']
    with (root / 'received.jsonl').open('a') as f:
        f.write(json.dumps(delivery) + '\n')
    if text == 'CLEAR':
        hook('SessionEnd', reason='clear')
        session = str(uuid.uuid4())
        hook('SessionStart')
        continue
    prompt = str(uuid.uuid4())
    hook('UserPromptSubmit', prompt_id=prompt, prompt=text)
    if 'VETO' in text:
        (mailbox / (key + '.not_submitted')).write_text('a prompt hook dropped it: vetoed')
        continue
    (mailbox / (key + '.accepted')).touch()
    if name == 'sous' and text.endswith('\nHOLD_SOUS_TURN'):
        while (fixture / 'hold-sous-turn').exists():
            time.sleep(0.05)
    if 'CHECK_PERMISSION' in text:
        for _ in range(2):
            hook('PermissionRequest', prompt_id=prompt)
            hook('Notification', prompt_id=prompt, notification_type='permission_prompt')
    if 'CHECK_ROUTING' in text:
        for cwd in [Path.cwd(), Path.cwd() / 'nested']:
            cwd.mkdir(exist_ok=True)
            subprocess.run([binary, 'status'], cwd=cwd, check=True, stdout=subprocess.DEVNULL)
        (root / 'routing-ok').touch()
    if 'STOP_IN_DESTRUCTOR' in text:
        # Python prints an exception raised in a destructor and carries on.
        class Stopped:
            def __del__(self):
                os.kill(os.getpid(), signal.SIGTERM)
        Stopped()
    if 'NESTED_SESSION' in text:
        # A Claude started inside this one shares its launch environment, not its session.
        nested = ("import json, os, subprocess, sys; subprocess.run([sys.argv[1], 'hook', '--marker'], check=True, text=True, "
                  "env=dict(os.environ, CLAUDE_CODE_CHILD_SESSION='1'), input=json.dumps(dict(session_id='nested-session', "
                  "hook_event_name='SessionStart', transcript_path=sys.argv[2])))")
        subprocess.run([sys.executable, '-c', nested, binary, str(root / 'nested.jsonl')], check=True)
        (root / 'nested-ran').touch()
    delay = re.search(r'sleep=([\d.]+)', text)
    if delay:
        time.sleep(float(delay.group(1)))
    if name == 'sous' and 'EXERCISE' in text:
        subprocess.run([binary, 'hire', 'worker'], check=True, stdout=subprocess.DEVNULL)
        subprocess.run([binary, 'ticket', 'worker', 'Write the test result'], check=True, stdout=subprocess.DEVNULL)
    if copied:
        transcript.touch()
    hook('Stop', prompt_id=prompt, last_assistant_message='SILENT' if 'CHECK_SILENT' in text else 'Completed by ' + name + ': ' + text)
