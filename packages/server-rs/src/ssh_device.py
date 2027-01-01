import sys, os, json, base64, subprocess, re, signal, atexit, shutil, threading, queue, time
import urllib.request, urllib.error, urllib.parse

MAX_OUTPUT = 64 * 1024
BINARY_SNIFF = 8192
MAX_DISPLAY = 4000
DEFAULT_READ = 2000
MAX_READ = 2000
MAX_LIST = 200
GREP_MAX = 200
GLOB_MAX = 500


def cap_output(text):
    data = text.encode('utf-8', 'replace')
    if len(data) <= MAX_OUTPUT:
        return text
    half = MAX_OUTPUT // 2
    head = data[:half].decode('utf-8', 'ignore')
    tail = data[-half:].decode('utf-8', 'ignore')
    return head + "\n... (" + str(len(data) - MAX_OUTPUT) + " bytes truncated) ...\n" + tail


def resolve(directory, raw=None):
    base = os.path.expanduser(directory or ".")
    if raw is None:
        return os.path.normpath(base)
    path = os.path.expanduser(str(raw))
    if not os.path.isabs(path):
        path = os.path.join(base, path)
    return os.path.normpath(path)


def require(inp, key):
    value = inp.get(key)
    if not isinstance(value, str):
        raise ValueError("Missing required argument: " + key)
    return value


def opt_bool(inp, key, default=False):
    value = inp.get(key)
    return value if isinstance(value, bool) else default


def opt_int(inp, key, default, minimum=None, maximum=None):
    value = inp.get(key)
    try:
        number = int(value)
    except Exception:
        number = default
    if minimum is not None:
        number = max(minimum, number)
    if maximum is not None:
        number = min(maximum, number)
    return number


def read_text(raw, path):
    try:
        with open(path, 'rb') as handle:
            data = handle.read()
    except FileNotFoundError:
        raise ValueError("File not found: " + raw)
    except PermissionError:
        raise ValueError("Permission denied: " + raw)
    except OSError as error:
        raise ValueError("Unable to read " + raw + ": " + str(error))
    try:
        return data.decode('utf-8')
    except UnicodeDecodeError:
        raise ValueError("Unable to read " + raw + ": file is not valid UTF-8")


def write_text(raw, path, content):
    try:
        if os.path.isdir(path):
            raise ValueError("Path is a directory, not a file: " + raw)
        parent = os.path.dirname(path)
        if parent:
            os.makedirs(parent, exist_ok=True)
        with open(path, 'w', encoding='utf-8', newline='') as handle:
            handle.write(content)
    except PermissionError:
        raise ValueError("Permission denied: " + raw)
    except OSError as error:
        raise ValueError("Unable to write " + raw + ": " + str(error))
    return len(content.encode('utf-8'))


def tool_read(inp, directory):
    raw = require(inp, 'path')
    offset = opt_int(inp, 'offset', 1)
    limit = opt_int(inp, 'limit', DEFAULT_READ)
    if offset <= 0:
        raise ValueError("Offset must be a positive integer")
    if limit <= 0:
        raise ValueError("Limit must be a positive integer")
    limit = min(limit, MAX_READ)
    path = resolve(directory, raw)
    content = read_text(raw, path)
    lines = content.split('\n')
    if lines and lines[-1] == '':
        lines.pop()
    total = len(lines)
    start = offset - 1
    page = [] if start >= total else lines[start:min(start + limit, total)]
    end = start + len(page)
    if not page:
        text = "Read file " + raw + ", 0 lines"
        if total > 0 and offset > total:
            text += " (offset " + str(offset) + " is past the end; the file has " + str(total) + (" line)" if total == 1 else " lines)")
    else:
        out = ["Read file " + raw + ", lines " + str(offset) + "-" + str(end)]
        for index, line in enumerate(page):
            out.append(str(offset + index) + ": " + line.rstrip('\r'))
        text = "\n".join(out)
    more = end < total
    if more:
        text += "\n[Output truncated. Continue reading with offset: " + str(end + 1) + "]"
    text = cap_output(text)
    return {"content": text, "metadata": {"path": path, "lines": len(page), "truncated": more}}


def tool_write(inp, directory):
    raw = require(inp, 'path')
    content = inp.get('content')
    if not isinstance(content, str):
        raise ValueError("Missing required argument: content")
    path = resolve(directory, raw)
    size = write_text(raw, path, content)
    return {"content": "Wrote file successfully.", "metadata": {"path": path, "bytes": size}}


def tool_edit(inp, directory):
    raw = require(inp, 'path')
    old = require(inp, 'oldString')
    new = require(inp, 'newString')
    replace_all = opt_bool(inp, 'replaceAll', False)
    if old == new:
        raise ValueError("No changes to apply: oldString and newString are identical.")
    if old == '':
        raise ValueError("oldString must not be empty. Use write to create or overwrite a file.")
    path = resolve(directory, raw)
    source = read_text(raw, path)
    occurrences = source.count(old)
    if occurrences == 0:
        raise ValueError("Could not find oldString in " + raw + ". It must match exactly, including whitespace and indentation.")
    if occurrences > 1 and not replace_all:
        raise ValueError("Found " + str(occurrences) + " matches for oldString, but expected exactly one. Add more surrounding context to make oldString unique, or set replaceAll to true to replace every occurrence.")
    if replace_all:
        replaced = source.replace(old, new)
        count = occurrences
    else:
        replaced = source.replace(old, new, 1)
        count = 1
    write_text(raw, path, replaced)
    plural = "replacement" if count == 1 else "replacements"
    return {"content": "Edited " + raw + " (" + str(count) + " " + plural + ")", "metadata": {"path": path, "occurrences": count}}


def walk_entries(root, include_hidden, out):
    try:
        children = sorted(os.listdir(root))
    except OSError:
        return
    for name in children:
        if name == '.git':
            continue
        if not include_hidden and name.startswith('.'):
            continue
        path = os.path.join(root, name)
        if os.path.islink(path):
            continue
        try:
            is_dir = os.path.isdir(path)
        except OSError:
            continue
        out.append((path, is_dir))
        if is_dir:
            walk_entries(path, include_hidden, out)


def tool_list(inp, directory):
    raw = inp.get('path')
    if raw is not None and not isinstance(raw, str):
        raise ValueError("Argument \"path\" must be a string")
    path = resolve(directory, raw)
    display = raw if raw else path
    if not os.path.exists(path):
        raise ValueError("Directory not found: " + display)
    if not os.path.isdir(path):
        raise ValueError("Path is not a directory: " + display)
    try:
        names = os.listdir(path)
    except PermissionError:
        raise ValueError("Permission denied: " + display)
    except OSError as error:
        raise ValueError("Unable to list " + display + ": " + str(error))
    items = []
    for name in names:
        try:
            is_dir = os.path.isdir(os.path.join(path, name))
        except OSError:
            is_dir = False
        items.append((name, is_dir))
    items.sort(key=lambda item: (not item[1], item[0].lower(), item[0]))
    total = len(items)
    listed = items[:MAX_LIST]
    if total == 0:
        text = "Directory " + display + " is empty"
    else:
        out = ["Directory " + display + ":"]
        for name, is_dir in listed:
            out.append(name + ("/" if is_dir else ""))
        if total > MAX_LIST:
            out.append("... (" + str(total - MAX_LIST) + " more entries truncated)")
        text = "\n".join(out)
    return {"content": cap_output(text), "metadata": {"path": path, "count": len(listed)}}


def expand_braces(pattern):
    start = pattern.find('{')
    if start < 0:
        if '}' in pattern:
            raise ValueError("Invalid glob: unmatched `}`")
        return [pattern]
    end = pattern.find('}', start + 1)
    if end < 0:
        raise ValueError("Invalid glob: unclosed `{`")
    body = pattern[start + 1:end]
    prefix = pattern[:start]
    suffix = pattern[end + 1:]
    out = []
    for alternative in body.split(','):
        out.extend(expand_braces(prefix + alternative + suffix))
    return out


def glob_regex(pattern):
    out = ['^']
    index = 0
    size = len(pattern)
    while index < size:
        ch = pattern[index]
        if ch == '*':
            if index + 1 < size and pattern[index + 1] == '*':
                while index + 1 < size and pattern[index + 1] == '*':
                    index += 1
                if index + 1 < size and pattern[index + 1] == '/':
                    out.append('(?:.*/)?')
                    index += 1
                else:
                    out.append('.*')
            else:
                out.append('.*')
        elif ch == '?':
            out.append('.')
        elif ch == '[':
            end = index + 1
            if end < size and pattern[end] in ('!', '^'):
                end += 1
            if end < size and pattern[end] == ']':
                end += 1
            while end < size and pattern[end] != ']':
                end += 1
            if end >= size:
                raise ValueError("Invalid glob: unclosed character class")
            body = pattern[index + 1:end]
            if body.startswith('!'):
                body = '^' + body[1:]
            out.append('[' + body + ']')
            index = end
        else:
            out.append(re.escape(ch))
        index += 1
    out.append('$')
    return re.compile(''.join(out))


class Glob:
    def __init__(self, pattern):
        normalized = pattern.replace('\\', '/')
        self.regexes = []
        for item in expand_braces(normalized):
            self.regexes.append(glob_regex(item))

    def match(self, text):
        normalized = text.replace('\\', '/')
        return any(regex.match(normalized) for regex in self.regexes)


def tool_glob(inp, directory):
    pattern = inp.get('pattern')
    if not isinstance(pattern, str):
        raise ValueError("Missing required field `pattern`")
    if pattern == '':
        raise ValueError("Pattern must not be empty")
    matcher = Glob(pattern)
    hidden = opt_bool(inp, 'hidden', False)
    limit = opt_int(inp, 'limit', GLOB_MAX, 1, GLOB_MAX)
    path_arg = inp.get('path') or '.'
    root = resolve(directory, path_arg)
    if not os.path.exists(root):
        raise ValueError("Path not found: " + path_arg)
    if not os.path.isdir(root):
        raise ValueError("Search path is not a directory: " + path_arg)
    base = resolve(directory)
    entries = []
    walk_entries(root, hidden, entries)
    matches = []
    for path, is_dir in entries:
        root_rel = os.path.relpath(path, root).replace(os.sep, '/')
        session_rel = os.path.relpath(path, base).replace(os.sep, '/')
        if not matcher.match(root_rel) and not matcher.match(session_rel):
            continue
        reported = session_rel if not session_rel.startswith('..') else root_rel
        matches.append(reported + ('/' if is_dir else ''))
    matches.sort()
    if not matches:
        return {"content": "No files found", "metadata": {"count": 0, "truncated": False}}
    shown = matches[:limit]
    truncated = len(matches) > len(shown)
    text = "\n".join(shown)
    if truncated:
        text += "\n... (results truncated)"
    return {"content": cap_output(text), "metadata": {"count": len(shown), "truncated": truncated}}


def tool_grep(inp, directory):
    pattern = inp.get('pattern')
    if not isinstance(pattern, str):
        raise ValueError("Missing required field `pattern`")
    if pattern == '':
        raise ValueError("Pattern must not be empty")
    literal = opt_bool(inp, 'literal', False)
    case_sensitive = opt_bool(inp, 'caseSensitive', True)
    source = re.escape(pattern) if literal else pattern
    flags = 0 if case_sensitive else re.IGNORECASE
    try:
        regex = re.compile(source, flags)
    except re.error as error:
        raise ValueError("Invalid regex pattern: " + str(error))
    include_raw = inp.get('include') or inp.get('glob')
    include = Glob(include_raw) if isinstance(include_raw, str) and include_raw else None
    context = opt_int(inp, 'context', 0, 0, 50)
    limit = opt_int(inp, 'limit', GREP_MAX, 1, GREP_MAX)
    hidden = opt_bool(inp, 'hidden', False)
    path_arg = inp.get('path') or '.'
    root = resolve(directory, path_arg)
    if not os.path.exists(root):
        raise ValueError("Path not found: " + path_arg)
    base = resolve(directory)
    files = []
    if os.path.isfile(root):
        files.append(root)
    else:
        entries = []
        walk_entries(root, hidden, entries)
        files = sorted(path for path, is_dir in entries if not is_dir)
    content = []
    size = 0
    matches = 0
    truncated = False
    for path in files:
        rel = os.path.relpath(path, base).replace(os.sep, '/')
        if rel.startswith('..'):
            rel = path.replace('\\', '/')
        if include is not None:
            name = os.path.basename(path)
            if not include.match(rel) and not include.match(name):
                continue
        try:
            with open(path, 'rb') as handle:
                data = handle.read()
        except OSError:
            continue
        if b'\x00' in data[:BINARY_SNIFF]:
            continue
        try:
            text = data.decode('utf-8')
        except UnicodeDecodeError:
            continue
        lines = text.splitlines()
        last_emitted = None
        for index, line in enumerate(lines):
            if not regex.search(line):
                continue
            matches += 1
            start = max(0, index - context)
            end = min(len(lines) - 1, index + context)
            begin = start if last_emitted is None or last_emitted < start else last_emitted + 1
            for current in range(begin, end + 1):
                preview = lines[current][:MAX_DISPLAY]
                formatted = rel + ":" + str(current + 1) + ": " + preview
                if size + len(formatted.encode('utf-8')) + 1 > MAX_OUTPUT:
                    truncated = True
                    break
                content.append(formatted)
                size += len(formatted.encode('utf-8')) + 1
                last_emitted = current
            if truncated or matches >= limit:
                truncated = truncated or matches >= limit
                break
        if truncated:
            break
    if not content:
        return {"content": "No matches found.", "metadata": {"matches": 0, "truncated": False}}
    text = "\n".join(content)
    if truncated:
        text += "\n... (results truncated)"
    return {"content": cap_output(text), "metadata": {"matches": matches, "truncated": truncated}}


def tool_shell(inp, directory):
    command = inp.get('command')
    if not isinstance(command, str) or command.strip() == '':
        raise ValueError("missing required string field `command`")
    timeout_ms = opt_int(inp, 'timeout', 120000, 1000, 600000)
    timeout_s = timeout_ms / 1000.0
    workdir = inp.get('workdir')
    if workdir is not None and not isinstance(workdir, str):
        raise ValueError("field `workdir` must be a string")
    cwd = resolve(directory, workdir)
    if not os.path.isdir(cwd):
        raise ValueError("working directory is not a directory: " + cwd)
    background = opt_bool(inp, 'background', False)
    shell = '/bin/bash' if os.path.exists('/bin/bash') else '/bin/sh'
    args = [shell, '-lc', command] if shell.endswith('bash') else [shell, '-c', command]
    if background:
        proc = subprocess.Popen(args, cwd=cwd, stdin=subprocess.DEVNULL, stdout=subprocess.DEVNULL, stderr=subprocess.DEVNULL, start_new_session=True)
        return {"content": "Command started in background (pid: " + str(proc.pid) + ")", "metadata": {"exitCode": None, "timedOut": False, "background": True, "pid": proc.pid, "workdir": cwd}}
    proc = subprocess.Popen(args, cwd=cwd, stdin=subprocess.DEVNULL, stdout=subprocess.PIPE, stderr=subprocess.PIPE, start_new_session=True)
    timed_out = False
    try:
        stdout, stderr = proc.communicate(timeout=timeout_s)
    except subprocess.TimeoutExpired:
        timed_out = True
        try:
            os.killpg(proc.pid, signal.SIGKILL)
        except OSError:
            proc.kill()
        stdout, stderr = proc.communicate()
    code = -1 if timed_out else proc.returncode
    out_text = stdout.decode('utf-8', 'replace').rstrip()
    err_text = stderr.decode('utf-8', 'replace').rstrip()
    if out_text and err_text:
        combined = out_text + "\n\n[stderr]\n" + err_text
    elif out_text:
        combined = out_text
    else:
        combined = err_text
    combined = cap_output(combined)
    content = combined if combined else "(no output)"
    if timed_out:
        content += "\n\n[command timed out after " + str(int(timeout_s)) + "s]"
    elif code != 0:
        content += "\n\n[exit code: " + str(code) + "]"
    return {"content": content, "metadata": {"exitCode": code, "timedOut": timed_out, "workdir": cwd}}


def op_list(inp, directory):
    path = resolve(directory, inp.get('path'))
    if not os.path.isdir(path):
        raise ValueError("Directory not found: " + str(inp.get('path')))
    entries = []
    for name in sorted(os.listdir(path)):
        try:
            is_dir = os.path.isdir(os.path.join(path, name))
        except OSError:
            is_dir = False
        entries.append({"name": name, "type": "directory" if is_dir else "file"})
    return {"data": {"path": path, "entries": entries}}


def op_find(inp, directory):
    root = resolve(directory, inp.get('root'))
    query = str(inp.get('query') or '').lower()
    kind = inp.get('kind')
    limit = int(inp.get('limit') or 50)
    matches = []

    def walk(base):
        try:
            names = sorted(os.listdir(base))
        except OSError:
            return
        for name in names:
            if name in ('.git', 'node_modules'):
                continue
            path = os.path.join(base, name)
            try:
                is_dir = os.path.isdir(path)
            except OSError:
                continue
            entry_kind = 'directory' if is_dir else 'file'
            rel = os.path.relpath(path, root).replace(os.sep, '/')
            if kind is None or kind == entry_kind:
                lower = rel.lower()
                if not query or query in lower:
                    if lower == query:
                        score = 0
                    elif lower.startswith(query):
                        score = 1
                    elif name.lower().startswith(query):
                        score = 2
                    else:
                        score = 3
                    matches.append((score, rel, entry_kind))
            if is_dir and not os.path.islink(path):
                walk(path)

    walk(root)
    matches.sort(key=lambda item: (item[0], item[1]))
    matches = matches[:limit]
    return {"data": [{"path": rel, "type": entry_kind} for _, rel, entry_kind in matches]}


def op_read_file(inp, directory):
    path = resolve(directory, inp.get('path'))
    try:
        with open(path, 'rb') as handle:
            data = handle.read()
    except FileNotFoundError:
        raise ValueError("File not found: " + str(inp.get('path')))
    except OSError as error:
        raise ValueError(str(error))
    return {"data": {"base64": base64.b64encode(data).decode('ascii')}}


def op_write_file(inp, directory):
    path = resolve(directory, inp.get('path'))
    data = base64.b64decode(inp.get('content_base64') or '')
    parent = os.path.dirname(path)
    if parent:
        os.makedirs(parent, exist_ok=True)
    try:
        with open(path, 'wb') as handle:
            handle.write(data)
    except OSError as error:
        raise ValueError(str(error))
    return {"data": {"path": path}}


# ---------------------------------------------------------------------------
# Remote MCP helpers: stdio servers and HTTP clients run on the SSH device.
# Nothing listens on a network port here; everything travels over the SSH pipe.
# ---------------------------------------------------------------------------

MAX_MCP_HTTP = 16 * 1024 * 1024
MCP_STDERR_CAP = 4000
_mcp_servers = {}
_mcp_lock = threading.Lock()
_mcp_seq = [0]


def _mcp_stderr_reader(stream, state):
    try:
        for raw in iter(stream.readline, b''):
            if not raw:
                break
            text = raw.decode('utf-8', 'replace')
            with _mcp_lock:
                state['stderr'] = (state['stderr'] + text)[-MCP_STDERR_CAP:]
    except Exception:
        pass


def _mcp_stdout_reader(stream, messages, sid):
    try:
        for raw in iter(stream.readline, b''):
            if not raw:
                break
            text = raw.decode('utf-8', 'replace').strip()
            if not text:
                continue
            try:
                messages.put(json.loads(text))
            except Exception:
                continue
    except Exception:
        pass
    messages.put({'__opencode_eof__': True})


def _mcp_stop(sid, terminate=True):
    with _mcp_lock:
        state = _mcp_servers.pop(sid, None)
    if state is None:
        return False
    proc = state['proc']
    if terminate and proc.poll() is None:
        try:
            os.killpg(os.getpgid(proc.pid), signal.SIGTERM)
        except Exception:
            try:
                proc.terminate()
            except Exception:
                pass
        try:
            proc.wait(timeout=0.5)
        except Exception:
            try:
                os.killpg(os.getpgid(proc.pid), signal.SIGKILL)
            except Exception:
                try:
                    proc.kill()
                except Exception:
                    pass
            try:
                proc.wait(timeout=0.5)
            except Exception:
                pass
    for stream in (proc.stdin, proc.stdout, proc.stderr):
        try:
            if stream is not None:
                stream.close()
        except Exception:
            pass
    return True


def _mcp_cleanup():
    with _mcp_lock:
        ids = list(_mcp_servers.keys())
    for sid in ids:
        try:
            _mcp_stop(sid, True)
        except Exception:
            pass


atexit.register(_mcp_cleanup)


def _mcp_exit(signum, frame):
    _mcp_cleanup()
    raise SystemExit(0)


for _sig in (signal.SIGTERM, signal.SIGHUP, signal.SIGINT):
    try:
        signal.signal(_sig, _mcp_exit)
    except Exception:
        pass


def op_mcp_start(inp, directory):
    command = inp.get('command')
    if not isinstance(command, list) or not command or any(not isinstance(part, str) or part == '' for part in command):
        raise ValueError("MCP command must be a non-empty list of strings")
    if len(command) > 64 or any(len(part) > 4096 for part in command):
        raise ValueError("MCP command is too long")
    program = command[0]
    resolved = shutil.which(program)
    if resolved is None:
        if os.path.sep in program and os.path.isfile(program) and os.access(program, os.X_OK):
            resolved = program
        else:
            raise ValueError(
                "MCP command not found on the SSH device: " + program
                + ". Install it on the device or switch MCP mode to This PC in Settings."
            )
    command = [resolved] + command[1:]
    env_input = inp.get('environment') or {}
    if not isinstance(env_input, dict):
        raise ValueError("MCP environment must be an object of strings")
    env = os.environ.copy()
    for key, value in env_input.items():
        if not isinstance(key, str) or not isinstance(value, str):
            raise ValueError("MCP environment values must be strings")
        env[key] = value
    cwd_input = inp.get('cwd')
    if cwd_input:
        if not isinstance(cwd_input, str):
            raise ValueError("MCP cwd must be a string")
        cwd = resolve(directory, cwd_input)
    else:
        cwd = resolve(directory)
    if not os.path.isdir(cwd):
        raise ValueError("MCP working directory not found: " + cwd)
    try:
        proc = subprocess.Popen(
            command,
            stdin=subprocess.PIPE,
            stdout=subprocess.PIPE,
            stderr=subprocess.PIPE,
            cwd=cwd,
            env=env,
            start_new_session=True,
            close_fds=True,
        )
    except FileNotFoundError:
        raise ValueError(
            "MCP command not found on the SSH device: " + program
            + ". Install it on the device or switch MCP mode to This PC in Settings."
        )
    except PermissionError:
        raise ValueError("MCP command is not executable on the SSH device: " + program)
    except OSError as error:
        raise ValueError("Unable to start MCP server on the SSH device: " + str(error))
    messages = queue.Queue()
    state = {'proc': proc, 'messages': messages, 'stderr': ''}
    threading.Thread(target=_mcp_stdout_reader, args=(proc.stdout, messages, ''), daemon=True).start()
    threading.Thread(target=_mcp_stderr_reader, args=(proc.stderr, state), daemon=True).start()
    with _mcp_lock:
        _mcp_seq[0] += 1
        sid = "mcp-" + str(_mcp_seq[0])
        _mcp_servers[sid] = state
    return {"data": {"id": sid, "pid": proc.pid}}


def op_mcp_send(inp, directory):
    sid = str(inp.get('id') or '')
    line = inp.get('line')
    if not isinstance(line, str):
        raise ValueError("Missing MCP message")
    if len(line.encode('utf-8')) > MAX_MCP_HTTP:
        raise ValueError("MCP message is too large")
    with _mcp_lock:
        state = _mcp_servers.get(sid)
    if state is None:
        raise ValueError("MCP server is not running on the SSH device")
    proc = state['proc']
    if proc.poll() is not None:
        with _mcp_lock:
            detail = state['stderr'].strip()
        raise ValueError("MCP server on the SSH device exited" + (": " + detail[-600:] if detail else ""))
    try:
        proc.stdin.write(line.encode('utf-8') + b'\n')
        proc.stdin.flush()
    except Exception as error:
        raise ValueError("Unable to write to MCP server on the SSH device: " + str(error))
    return {"data": {"sent": True}}


def op_mcp_poll(inp, directory):
    sid = str(inp.get('id') or '')
    with _mcp_lock:
        state = _mcp_servers.get(sid)
    if state is None:
        raise ValueError("MCP server is not running on the SSH device")
    messages = []
    eof = False
    for _ in range(100):
        try:
            message = state['messages'].get_nowait()
        except queue.Empty:
            break
        if isinstance(message, dict) and message.get('__opencode_eof__'):
            eof = True
            continue
        messages.append(message)
    proc = state['proc']
    with _mcp_lock:
        stderr = state['stderr']
    code = proc.poll()
    return {"data": {
        "messages": messages,
        "eof": eof,
        "exited": code is not None,
        "exitCode": code,
        "stderr": stderr[-2000:],
    }}


def op_mcp_close(inp, directory):
    sid = str(inp.get('id') or '')
    return {"data": {"closed": _mcp_stop(sid, True)}}


class _NoRedirect(urllib.request.HTTPRedirectHandler):
    def redirect_request(self, req, fp, code, msg, headers, newurl):
        raise ValueError("MCP HTTP redirect refused for safety")


def _mcp_json_rpc_match(message, expected_id):
    if not isinstance(message, dict):
        return None
    rid = message.get('id')
    if isinstance(rid, bool):
        return None
    if isinstance(rid, (int, float)) and int(rid) == expected_id:
        return message
    if isinstance(rid, str):
        try:
            if int(rid) == expected_id:
                return message
        except Exception:
            pass
    return None


def _mcp_parse_sse_line(parser, line_text):
    line = line_text.rstrip('\r\n')
    if line == '':
        return parser.get('flush')
    if line.startswith(':'):
        return None
    if line.startswith('data:'):
        data = line[5:]
        if data.startswith(' '):
            data = data[1:]
        parser['data'].append(data)
    return None


def _mcp_http_request(inp, directory):
    url = inp.get('url')
    if not isinstance(url, str) or not url:
        raise ValueError("Missing MCP URL")
    parsed = urllib.parse.urlparse(url)
    if parsed.scheme not in ('http', 'https') or not parsed.netloc:
        raise ValueError("MCP URL must use http or https")
    method = str(inp.get('method') or 'POST').upper()
    if method not in ('POST', 'DELETE'):
        raise ValueError("Unsupported MCP HTTP method")
    raw_headers = inp.get('headers') or {}
    headers = {}
    if isinstance(raw_headers, dict):
        items = raw_headers.items()
    elif isinstance(raw_headers, list):
        items = raw_headers
    else:
        raise ValueError("MCP headers must be an object or list")
    for key, value in items:
        if not isinstance(key, str) or not isinstance(value, str):
            raise ValueError("MCP header names and values must be strings")
        if any(ch in key + value for ch in ('\r', '\n')):
            raise ValueError("Invalid MCP header")
        headers[key] = value
    headers['Content-Type'] = 'application/json'
    headers['Accept'] = 'application/json, text/event-stream'
    session_id = inp.get('sessionId')
    if isinstance(session_id, str) and session_id:
        headers['mcp-session-id'] = session_id
    expected = inp.get('expectedId')
    if expected is not None and not isinstance(expected, int):
        try:
            expected = int(expected)
        except Exception:
            expected = None
    timeout_ms = opt_int(inp, 'timeoutMs', 120000, 1000, 600000)
    timeout_s = timeout_ms / 1000.0
    body = inp.get('body')
    data = body.encode('utf-8') if isinstance(body, str) else None
    opener = urllib.request.build_opener(_NoRedirect())
    req = urllib.request.Request(url, data=data, headers=headers, method=method)
    try:
        response = opener.open(req, timeout=timeout_s)
    except urllib.error.HTTPError as error:
        try:
            preview = error.read(2000).decode('utf-8', 'replace').strip()
        except Exception:
            preview = ''
        detail = 'MCP HTTP request failed (' + str(error.code) + ')' + (': ' + preview if preview else '')
        raise ValueError(detail)
    except ValueError:
        raise
    except Exception as error:
        raise ValueError("MCP HTTP request failed: " + str(error))
    try:
        new_session = None
        try:
            raw_session = response.headers.get('mcp-session-id')
            if raw_session:
                new_session = raw_session
        except Exception:
            pass
        content_type = ''
        try:
            content_type = (response.headers.get('Content-Type') or '').lower()
        except Exception:
            pass
        if method == 'DELETE' or expected is None:
            try:
                response.read(4096)
            except Exception:
                pass
            return {"data": {"sessionId": new_session, "status": getattr(response, 'status', 200)}}
        if 'text/event-stream' in content_type:
            parser = {'data': []}
            total = 0
            while True:
                raw_line = response.readline()
                if not raw_line:
                    break
                total += len(raw_line)
                if total > MAX_MCP_HTTP:
                    raise ValueError("MCP SSE response exceeded size limit")
                line = raw_line.decode('utf-8', 'replace')
                stripped = line.rstrip('\r\n')
                if stripped == '':
                    if parser['data']:
                        payload = '\n'.join(parser['data'])
                        parser['data'] = []
                        try:
                            message = json.loads(payload)
                        except Exception:
                            message = None
                        if isinstance(message, list):
                            found = next((m for m in message if _mcp_json_rpc_match(m, expected) is not None), None)
                        else:
                            found = _mcp_json_rpc_match(message, expected)
                        if found is not None:
                            return {"data": {"sessionId": new_session, "response": found}}
                elif not stripped.startswith(':') and stripped.startswith('data:'):
                    value = stripped[5:]
                    if value.startswith(' '):
                        value = value[1:]
                    parser['data'].append(value)
            if parser['data']:
                try:
                    message = json.loads('\n'.join(parser['data']))
                except Exception:
                    message = None
                found = next((m for m in message if _mcp_json_rpc_match(m, expected) is not None), None) if isinstance(message, list) else _mcp_json_rpc_match(message, expected)
                if found is not None:
                    return {"data": {"sessionId": new_session, "response": found}}
            raise ValueError("MCP SSE response did not include a matching JSON-RPC response")
        raw = response.read(MAX_MCP_HTTP + 1)
        if len(raw) > MAX_MCP_HTTP:
            raise ValueError("MCP HTTP response exceeded size limit")
        text = raw.decode('utf-8', 'replace')
        if text.strip() == '':
            raise ValueError("MCP server returned an empty response body")
        try:
            message = json.loads(text)
        except Exception as error:
            raise ValueError("invalid JSON from MCP server: " + str(error))
        if isinstance(message, list):
            found = next((m for m in message if _mcp_json_rpc_match(m, expected) is not None), None)
        else:
            found = _mcp_json_rpc_match(message, expected)
        if found is None:
            raise ValueError("MCP server returned a response with an unexpected id")
        return {"data": {"sessionId": new_session, "response": found}}
    finally:
        try:
            response.close()
        except Exception:
            pass


TOOLS = {
    'read': tool_read,
    'write': tool_write,
    'edit': tool_edit,
    'list': tool_list,
    'glob': tool_glob,
    'grep': tool_grep,
    'shell': tool_shell,
    'bash': tool_shell,
    '_list': op_list,
    '_find': op_find,
    '_read_file': op_read_file,
    '_write_file': op_write_file,
    '_mcp_start': op_mcp_start,
    '_mcp_send': op_mcp_send,
    '_mcp_poll': op_mcp_poll,
    '_mcp_close': op_mcp_close,
    '_mcp_http': _mcp_http_request,
}


def dispatch(request):
    op = request.get('op') or request.get('tool')
    handler = TOOLS.get(op)
    if handler is None:
        raise ValueError("Unsupported remote tool: " + str(op))
    inp = request.get('input')
    if not isinstance(inp, dict):
        inp = {}
    return handler(inp, request.get('directory') or '.')


for raw_bytes in sys.stdin.buffer:
    try:
        line = raw_bytes.decode('utf-8', 'replace').strip()
    except Exception:
        continue
    if not line:
        continue
    try:
        request = json.loads(line)
    except Exception:
        continue
    rid = request.get('id')
    try:
        result = dispatch(request)
        response = {"id": rid, "ok": True}
        response.update(result or {})
    except Exception as error:
        response = {"id": rid, "ok": False, "error": str(error)}
    try:
        sys.stdout.write(json.dumps(response, ensure_ascii=False, separators=(',', ':')) + "\n")
        sys.stdout.flush()
    except BrokenPipeError:
        break
