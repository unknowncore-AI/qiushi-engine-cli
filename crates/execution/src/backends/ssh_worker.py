"""Private POSIX execution adapter sent through an authenticated SSH channel.

The helper owns only process receipts. Parent connection loss never dispatches
again or claims cancellation. fcntl ownership prevents stale PID signalling.
"""
import base64, datetime, fcntl, hashlib, json, os, selectors, shutil, signal, subprocess, sys, time


def stamp():
    return datetime.datetime.now(datetime.timezone.utc).isoformat().replace('+00:00', 'Z')


def save(path, data):
    temp = path + '.tmp-' + str(os.getpid())
    with open(temp, 'w') as f:
        json.dump(data, f, separators=(',', ':')); f.flush(); os.fsync(f.fileno())
    os.replace(temp, path)


def load(path):
    with open(path) as f:
        return json.load(f)


def locked(path, blocking=True, shared=False):
    f = open(path, 'a+b')
    try:
        fcntl.flock(f, (fcntl.LOCK_SH if shared else fcntl.LOCK_EX) | (0 if blocking else fcntl.LOCK_NB))
    except BlockingIOError:
        f.close(); return None
    return f


def terminal(r):
    return r['status'] in ('completed', 'failed', 'cancelled', 'timed_out')


def observe(job):
    r = load(job + '/receipt.json')
    if not terminal(r) and r['status'] != 'unknown':
        # Shared probes cannot mistake another observer for the exclusive owner.
        owner = locked(job + '/owner.lock', False, shared=True)
        if owner:
            r = load(job + '/receipt.json')
            if not terminal(r) and r['status'] != 'unknown':
                r.update(status='unknown', error='remote supervisor is absent; process state requires reconciliation')
                save(job + '/receipt.json', r)
            owner.close()
    return r


def pause_admission(job, receipt):
    while os.path.exists(job+'/pause') and not os.path.exists(job+'/cancel'):
        if receipt['status'] != 'paused':
            receipt['status'] = 'paused'; save(job+'/receipt.json', receipt)
        time.sleep(.01)
    if receipt['status'] == 'paused':
        receipt['status'] = 'queued'; save(job+'/receipt.json', receipt)


def guard_slot(owner, launch):
    """On Linux the inherited slot outlives the controller if it dies with work in flight."""
    if sys.platform != 'linux':
        return
    import ctypes
    libc = ctypes.CDLL(None, use_errno=True)
    def adopt():
        if libc.prctl(36, 1, 0, 0, 0) != 0:  # PR_SET_CHILD_SUBREAPER
            error = ctypes.get_errno()
            raise OSError(error, os.strerror(error))
    adopt()
    if os.fork() == 0:
        # The controller normally reaps its own tree. This flag is not inherited.
        adopt()
        return
    try:
        launch.close()
        owner.close()
        while True:
            os.waitpid(-1, WALL)
    except ChildProcessError:
        pass
    finally:
        # Only the controller can publish a receipt or return to the launch path.
        os._exit(0)


WALL = 0x40000000  # Linux __WALL includes clone children with a non-SIGCHLD exit signal.


def remaining_children(slot):
    if slot is None or sys.platform != 'linux':
        return False
    try:
        while True:
            pid, _ = os.waitpid(-1, os.WNOHANG | WALL)
            if not pid:
                return True
    except ChildProcessError:
        return False


def stop_child(pid, flags=0):
    # During vfork the parent cannot stop until its child execs or exits.
    # Stop the owned leader before signalling the rest of its group.
    os.kill(pid, signal.SIGSTOP)
    return os.waitid(os.P_PID, pid, os.WSTOPPED | os.WNOHANG | os.WNOWAIT | flags) is not None


def signal_adopted(sig):
    # Only this thread waits on these children. Keep each identified child
    # unreaped through the signal so the kernel cannot recycle its PID.
    try:
        with open('/proc/thread-self/children') as children:
            pids = list(map(int, children.read().split()))
    except FileNotFoundError:
        # Linux can omit the children file. waitid below still establishes
        # direct parenthood before any PID or process group is signalled.
        pids = (int(name) for name in os.listdir('/proc') if name.isdigit())
    found = False
    stopped = True
    for pid in pids:
        try:
            flags = os.WNOWAIT | os.WNOHANG | WALL
            if os.waitid(os.P_PID, pid, os.WEXITED | flags) is not None:
                continue
            found = True
            if sig == signal.SIGSTOP and not stop_child(pid, WALL):
                stopped = False
                continue
            # Only the leader of a new session has a private process group.
            if os.getsid(pid) == pid:
                os.killpg(pid, sig)
            elif sig != signal.SIGSTOP:
                os.kill(pid, sig)
        except (ChildProcessError, ProcessLookupError):
            continue
    return found and stopped


def acquire_slot(cfg, job, receipt):
    slots = cfg['state_root'] + '/capacity'
    os.makedirs(slots, mode=0o700, exist_ok=True)
    waiting = False
    try:
        while True:
            pause_admission(job, receipt)
            if os.path.exists(job + '/cancel'):
                receipt.update(status='cancelled', completed_at=stamp())
                save(job + '/receipt.json', receipt)
                return None
            for index in range(cfg['max_concurrent']):
                slot = locked(slots + '/' + str(index) + '.lock', False)
                if slot:
                    return slot
            if not waiting:
                open(job + '/capacity-wait', 'a').close()
                waiting = True
            time.sleep(.05)
    finally:
        if waiting:
            os.unlink(job + '/capacity-wait')


def observed_receipt(job):
    receipt = observe(job)
    if receipt['status'] == 'queued' and os.path.exists(job + '/capacity-wait'):
        receipt['capacity_wait'] = True
    return receipt


class JobControl:
    def __init__(self):
        self.pause_sent = False
        self.since = None
        self.elapsed = 0
        self.stopping = None
        self.sent_at = None
        self.killed = False

    def suspend(self, job, receipt, pid, stopping, send):
        if not stopping and os.path.exists(job+'/pause'):
            if self.since is not None: return
            self.pause_sent = True
            if pid is not None and not stop_child(pid): return
            stopped = send(signal.SIGSTOP)
            if pid is None and not stopped: return
            self.since = time.monotonic(); receipt['status'] = 'paused'
        else:
            # Resume can arrive after SIGSTOP but before waitid observes the stop.
            if not self.pause_sent: return
            send(signal.SIGCONT)
            self.pause_sent = False
            if self.since is None: return
            self.elapsed += time.monotonic()-self.since; self.since = None; receipt['status'] = 'running'
        save(job+'/receipt.json', receipt)

    def update(self, job, receipt, pid, started, timeout_ms, send, close_input):
        if self.killed:
            return
        cancel = os.path.exists(job+'/cancel')
        force = cancel and os.path.exists(job+'/force-cancel')
        if not force:
            self.suspend(job, receipt, pid, self.stopping or cancel, send)
        if self.stopping is None:
            if cancel:
                self.stopping = 'cancelled'
            elif timeout_ms is not None and ((self.since or time.monotonic())-started-self.elapsed)*1000 >= timeout_ms:
                self.stopping = 'timed_out'
            else:
                return
            close_input()
            if not force:
                send(signal.SIGTERM)
                self.sent_at = time.monotonic()
                return
        if force or time.monotonic()-self.sent_at >= .2:
            send(signal.SIGKILL)
            self.killed = True

    def finishing(self, slot, job, receipt, started, timeout_ms):
        if not remaining_children(slot):
            return False
        if receipt.pop('pid', None) is not None:
            save(job+'/receipt.json', receipt)
        if self.killed:
            signal_adopted(signal.SIGKILL)
        else:
            self.update(job, receipt, None, started, timeout_ms, signal_adopted, lambda: None)
        return True


def prepare_launch(cfg, request, job, receipt, owner, terminal=False):
    # Interactive shells without resource limits do not consume a batch slot.
    admitted = not terminal or request.get('resources') is not None or any(
        value is not None for value in request.get('limits', {}).values())
    while True:
        slot = acquire_slot(cfg, job, receipt) if admitted else None
        if admitted and slot is None:
            return None
        if not admitted:
            pause_admission(job, receipt)
            if os.path.exists(job+'/cancel'):
                receipt.update(status='cancelled', completed_at=stamp())
                save(job+'/receipt.json', receipt)
                return None
        root = os.path.realpath(cfg['workspace_root'])
        cwd = os.path.realpath(os.path.join(root, request.get('cwd', '.')))
        if os.path.commonpath((root, cwd)) != root or not os.path.isdir(cwd):
            raise ValueError('remote cwd must be a directory inside the configured remote workspace')
        env = {k:v for k,v in os.environ.items() if k in ('PATH','LANG','LC_ALL','TZ')}
        env['HOME'] = root
        if terminal:
            env['TERM'] = 'xterm-256color'
        env.update(request.get('env', {}))
        command = request['command']
        if request.get('environment_ref'):
            binding = verify_environment(load(job+'/environment.json'), request['environment_ref'], root)
            command = activate_environment(request, env, cwd, binding)
            receipt['environment'] = binding
            save(job+'/receipt.json', receipt)

        # Serialize just this job's spawn and first running receipt with controls.
        # A pause during preparation must not keep a free slot from a peer.
        launch = locked(job+'/launch.lock')
        if not os.path.exists(job+'/cancel') and not os.path.exists(job+'/pause'):
            if slot:
                guard_slot(owner, launch)
            return launch, slot, cwd, env, command
        launch.close()
        if slot:
            slot.close()


def work(cfg, request, job, receipt, owner):
    os.setsid()
    null = os.open(os.devnull, os.O_RDWR)
    for fd in (0, 1, 2):
        os.dup2(null, fd)
    if null > 2:
        os.close(null)
    slot = None
    process = None
    try:
        limits = request.get('limits', {})
        def apply_limits():
            import resource
            for key, code in [('address_space_bytes', resource.RLIMIT_AS), ('cpu_time_seconds', resource.RLIMIT_CPU)]:
                if key in limits:
                    value = int(limits[key]); resource.setrlimit(code, (value, value))
        prepared = prepare_launch(cfg, request, job, receipt, owner)
        if prepared is None:
            return
        launch, slot, cwd, env, command = prepared
        with launch:
            # Registration precedes spawn. No later RPC retries this spawn, including
            # when the owner died between Popen and recording its actual identity.
            input_data = request.get('stdin')
            process = subprocess.Popen(command, cwd=cwd, env=env, stdin=subprocess.PIPE if input_data is not None else subprocess.DEVNULL,
                stdout=subprocess.PIPE, stderr=subprocess.PIPE, start_new_session=True, preexec_fn=apply_limits)
            receipt.update(status='running', pid=process.pid, started_at=stamp())
            save(job+'/receipt.json', receipt)
        selector=selectors.DefaultSelector(); outputs={}; digests={}; counts={}; totals={}
        for name, pipe in [('stdout',process.stdout),('stderr',process.stderr)]:
            os.set_blocking(pipe.fileno(),False); selector.register(pipe, selectors.EVENT_READ, name)
            outputs[name]=open(job+'/'+name,'wb');digests[name]=hashlib.sha256();counts[name]=0;totals[name]=0
        pending = memoryview(input_data.encode('utf-8')) if input_data is not None else None
        if pending is not None:
            os.set_blocking(process.stdin.fileno(), False)
            if pending:
                selector.register(process.stdin, selectors.EVENT_WRITE, 'stdin')
            else:
                process.stdin.close()
        def close_input():
            if process.stdin is not None and not process.stdin.closed:
                try: selector.unregister(process.stdin)
                except KeyError: pass
                process.stdin.close()
        started = time.monotonic()
        control = JobControl()
        cap=request.get('max_output_bytes')
        while True:
            for key,_ in selector.select(.02):
                if key.data == 'stdin':
                    try:
                        count = os.write(key.fileobj.fileno(), pending[:65536])
                        pending = pending[count:]
                        if not pending: close_input()
                    except BrokenPipeError: close_input()
                    except BlockingIOError: pass
                    continue
                data=os.read(key.fileobj.fileno(),65536);name=key.data
                if not data:
                    selector.unregister(key.fileobj);continue
                totals[name]+=len(data);part=data if cap is None else data[:max(0,cap-counts[name])]
                outputs[name].write(part);outputs[name].flush();digests[name].update(part);counts[name]+=len(part)
            if process.returncode is None and os.waitid(os.P_PID, process.pid, os.WEXITED|os.WNOHANG|os.WNOWAIT):
                # Keep the unreaped leader identity through process-group cleanup.
                try: os.killpg(process.pid,signal.SIGKILL)
                except ProcessLookupError: pass
                code=process.wait()
                close_input()
            if process.returncode is not None:
                if control.finishing(slot, job, receipt, started, request.get('timeout_ms')):
                    continue
                # Pipe tails were written before waitid; drain them without an
                # unbounded read or depending on descendants keeping fds open.
                for key in list(selector.get_map().values()):
                    while True:
                        try: data=os.read(key.fileobj.fileno(),65536)
                        except BlockingIOError: break
                        if not data: break
                        name=key.data;totals[name]+=len(data);part=data if cap is None else data[:max(0,cap-counts[name])]
                        outputs[name].write(part);digests[name].update(part);counts[name]+=len(part)
                break
            control.update(job, receipt, process.pid, started, request.get('timeout_ms'),
                           lambda sig: os.killpg(process.pid, sig), close_input)
        for name,f in outputs.items():
            f.flush();os.fsync(f.fileno());f.close()
            receipt[name+'_truncated']=totals[name]>counts[name]
            receipt[name]={'asset_id':'execution:'+request['execution_id']+':'+name,'uri':'execution://'+request['execution_id']+'/'+name,'media_type':'application/octet-stream','sha256':digests[name].hexdigest(),'size_bytes':counts[name]}
        receipt.update(status=control.stopping or ('completed' if code==0 else 'failed'),pid=process.pid,exit_code=code,completed_at=stamp())
        if code != 0: receipt['error']='remote process exited with code '+str(code)
        save(job+'/receipt.json',receipt)
    except BaseException as error:
        if process is not None and process.returncode is None:
            try: os.killpg(process.pid,signal.SIGKILL)
            except ProcessLookupError: pass
            process.wait()
        if remaining_children(slot):
            receipt.update(status='unknown',error=str(error))
        else:
            receipt.update(status='failed',error=str(error),completed_at=stamp())
        save(job+'/receipt.json',receipt)
    finally:
        if slot: slot.close()
        owner.close()


def apply_holds(job, receipt, payload):
    # Session pauses only hold starts. Job controls also apply after spawn.
    # Keep their independent ordering across lost replies and delayed RPCs.
    path = job+'/holds.json'
    marker = job+'/pause'
    holds = load(path) if os.path.exists(path) else {}
    updates = {}
    if payload['op'] != 'admission':
        updates['job'] = dict(sequence=payload.get('sequence'), action=payload['op'])
    queued = not receipt.get('started_at') and not receipt.get('pid')
    if queued and payload.get('admission'):
        updates['session'] = payload['admission']
    if not updates:
        return
    changed = False
    for name, update in updates.items():
        previous = holds.get(name)
        if previous and previous.get('sequence') is not None:
            if update.get('sequence') is None or update['sequence'] <= previous['sequence']:
                continue
        if previous != update:
            holds[name] = update
            changed = True
    if changed:
        save(path, holds)
    paused = holds.get('job', {}).get('action') == 'pause'
    if queued and holds.get('session', {}).get('action') == 'pause':
        paused = True
    if paused != os.path.exists(marker):
        if paused:
            with open(marker, 'ab') as f: os.fsync(f.fileno())
        else:
            os.unlink(marker)


def main(payload):
    if not hasattr(os,'waitid') or not hasattr(os,'fork'):
        raise ValueError('SSH execution requires a POSIX Python with fork and waitid/WNOWAIT')
    cfg=payload['config'];op=payload['op']
    if op.startswith('file_upload_'):
        return remote_upload_operation(cfg['workspace_root'], cfg['state_root'], payload)
    if op.startswith('file_'):
        return remote_file_operation(cfg['workspace_root'], payload)
    if op=='environment_probe':
        return verify_environment(payload['environment'], payload['reference'], cfg['workspace_root'])
    if op=='probe':
        if not os.path.isdir(cfg['workspace_root']): raise ValueError('remote workspace does not exist')
        return remote_resources()
    root=os.path.realpath(cfg['workspace_root']);state=os.path.realpath(os.path.expanduser(cfg['state_root']))
    cfg['state_root']=state
    if os.path.commonpath((root,state)) == root: raise ValueError('remote execution state must be outside remote workspace')
    os.makedirs(state,mode=0o700,exist_ok=True)
    binding_lock=locked(state+'/binding.lock')
    binding_path=state+'/workspace.json'
    if os.path.exists(binding_path):
        if load(binding_path).get('workspace_root') != root: raise ValueError('remote state belongs to another workspace')
    else: save(binding_path, {'workspace_root':root})
    binding_lock.close()
    ident=payload['native_id']
    if not ident or any(c not in 'abcdefghijklmnopqrstuvwxyzABCDEFGHIJKLMNOPQRSTUVWXYZ0123456789-_' for c in ident): raise ValueError('invalid remote execution identity')
    job=state+'/'+ident
    if op=='purge':
        dispatch=locked(state+'/dispatch.lock')
        if not os.path.exists(job): return True
        request=load(job+'/request.json')
        if request.get('run_id') != payload.get('run_id'): raise ValueError('remote execution owner differs')
        owner=locked(job+'/owner.lock',False)
        if not owner: return False
        if not terminal(load(job+'/receipt.json')): return False
        shutil.rmtree(job)
        return True
    if op in ('start', 'terminal_start'):
        dispatch=locked(state+'/dispatch.lock');os.makedirs(job,mode=0o700,exist_ok=True)
        request=payload['request'];path=job+'/request.json'
        mode = {'mode':'terminal','size':payload['size']} if op=='terminal_start' else {'mode':'pipes'}
        if os.path.exists(path):
            if load(path)!=request: raise ValueError('remote execution identity has a different request')
            existing_mode = load(job+'/io.json') if os.path.exists(job+'/io.json') else {'mode':'pipes'}
            existing_mode.pop('force_cancel_supported', None)
            if existing_mode != mode: raise ValueError('remote execution identity has a different terminal request')
            dispatch.close();return observe(job)
        owner=locked(job+'/owner.lock')
        if request.get('environment_ref'):
            if not payload.get('environment'): raise ValueError('selected environment definition is absent')
            save(job+'/environment.json',payload['environment'])
        save(path,request)
        save(job+'/io.json', {**mode, 'force_cancel_supported': True})
        if op=='terminal_start':
            for name in ('terminal-output','terminal-commands','terminal-queue'):
                os.makedirs(job+'/'+name, mode=0o700, exist_ok=True)
            stream = request.get('max_output_bytes') is None
            if stream:
                with open(job+'/stdout', 'wb') as output: output.flush(); os.fsync(output.fileno())
            save(job+'/terminal-output/index.json', {'oldest':0,'end':0,'storage':'stream' if stream else 'segments'})
            save(job+'/terminal-meta.json', {'size':payload['size'],'input_cursor':0,'command_cursor':0})
        receipt=payload['receipt'];receipt['backend_execution_id']=ident;receipt['workspace_root']=root;save(job+'/receipt.json',receipt)
        pid=os.fork()
        if pid==0:
            dispatch.close()
            (tty_work if op=='terminal_start' else work)(cfg,request,job,receipt,owner)
            os._exit(0)
        owner.close();dispatch.close();return receipt
    if not os.path.isfile(job+'/request.json'): raise ValueError('remote execution registration is not present; no implicit redispatch')
    if op.startswith('terminal_'):
        if load(job+'/io.json')['mode'] != 'terminal': raise ValueError('execution does not own an interactive terminal')
        if op=='terminal_attach': return tty_attach(job, payload)
        if op in ('terminal_input','terminal_resize'): return tty_command(job, payload)
    if op=='receipt': return observed_receipt(job)
    if op in ('cancel', 'force_cancel'):
        with locked(job+'/launch.lock'):
            r=observe(job)
            if not terminal(r) and r['status']!='unknown':
                if op=='force_cancel':
                    if not load(job+'/io.json').get('force_cancel_supported'):
                        raise ValueError('remote execution supervisor does not support immediate termination')
                    if (r['backend_execution_id'], r['execution_id'], r.get('run_id')) != (ident, payload['execution_id'], payload.get('run_id')):
                        raise ValueError('remote execution owner differs')
                    save(job+'/force-cancel', True)
                with open(job+'/cancel','ab') as f: f.flush();os.fsync(f.fileno())
            return observe(job)
    if op in ('pause', 'resume', 'admission'):
        with locked(job+'/launch.lock'):
            r = observe(job)
            if not terminal(r) and r['status'] != 'unknown':
                apply_holds(job, r, payload)
        return observed_receipt(job)
    if op=='output':
        stream=payload['stream']
        if stream not in ('stdout','stderr'): raise ValueError('invalid stream')
        offset=payload['offset'];limit=min(payload['max_bytes'],1048576)
        try:
            with open(job+'/'+stream,'rb') as f:
                size=os.fstat(f.fileno()).st_size;f.seek(offset);data=f.read(min(limit,max(0,size-offset)))
        except FileNotFoundError:
            receipt=load(job+'/receipt.json')
            if receipt.get(stream) is not None:
                raise FileNotFoundError('retained '+stream+' output is missing for execution '+receipt['execution_id'])
            size=0;data=b''
        return {'data':list(data),'offset':offset,'next_offset':offset+len(data),'total_bytes':size,'truncated':offset+len(data)<size}
    raise ValueError('unknown SSH execution operation')

try:
    print(json.dumps({'ok':main(control_payload)},separators=(',',':')))
except Exception as error:
    print(json.dumps({'error':str(error)},separators=(',',':')))
    sys.exit(1)
