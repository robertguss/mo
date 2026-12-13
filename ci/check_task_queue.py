#!/usr/bin/env python3
"""The task queue: its simulation tests, then the real program over loopback."""
import collections
import datetime
import http.client
import json
import os
import pathlib
import select
import signal
import socket
import subprocess
import sys
import tempfile
import time


FOLDER = 'services/task-queue'
TOKEN = 'TaskQueueCanary42'
JOB_QUEUE_RESULTS = 31
QUEUE_TEST_RESULTS = 23
MAIN_RESULTS = 12
SERVICE_CHECKS = [*(f'Main.service.promise.{n}' for n in range(1, 8)), 'Main.service.recovery']
DESCRIPTION_LIMIT = 4096
INT = {'type': 'integer'}
INITIALIZE = {'jsonrpc': '2.0', 'id': 1, 'method': 'initialize', 'params': {
    'protocolVersion': '2025-06-18', 'capabilities': {},
    'clientInfo': {'name': 'check', 'version': '1'}}}
ALL_JOBS = 'all_jobs'


def add_queue_revision(queue):
    body = queue.read_text().replace('expose Queue,', 'expose Queue, restore,')
    body = body.replace('  next_id: Int\n', '  next_id: Int\n  revision: Int\n')
    body = body.replace('Queue(jobs:', 'Queue(revision: 1, jobs:')
    body += ("\nfn restore(jobs: Map(Int, Job), next_id: Int, revision: Int) : Queue\n"
             "  kept = jobs.values.map(fn(job) (job.id, job) end).to_map\n"
             "  top = case jobs.values.map(fn(job) job.id + 1 end).max\n"
             "    Some(id): id\n    None: next_id\n  end\n"
             "  return Queue(jobs: kept, next_id: top, revision: revision) if top > next_id\n"
             "  Queue(jobs: kept, next_id: next_id, revision: revision)\nend\n")
    queue.write_text(body)


class Queue:
    """One mo serve process and an MCP HTTP client against the task-queue api."""

    def __init__(self, binary, data):
        self.process = subprocess.Popen(
            [str(binary), 'serve', f'{FOLDER}/main.mo', '--port', '0', '--data', str(data)],
            env={**os.environ, 'QUEUE_TOKEN': TOKEN}, stdout=subprocess.PIPE,
            stderr=subprocess.PIPE, bufsize=0)
        try:
            self.port = self.listening()
        except BaseException:
            # A server that never says it is listening is still running; don't orphan it.
            self.kill()
            raise
        self.next_id = 100
        self.session_id = None

    def listening(self):
        line = b''
        limit = time.monotonic() + 30
        while not line.endswith(b'\n'):
            assert select.select([self.process.stdout], [], [], limit - time.monotonic())[0], line
            chunk = self.process.stdout.read(1)
            assert chunk, (line, self.process.stderr.read())
            line += chunk
        prefix, suffix = b'mo serve: listening on http://127.0.0.1:', b'\n'
        assert line.startswith(prefix) and line.endswith(suffix), line
        return int(line[len(prefix):-len(suffix)])

    def post(self, body, token=TOKEN, return_headers=False):
        connection = http.client.HTTPConnection('127.0.0.1', self.port, timeout=30)
        headers = {
            'Authorization': f'Bearer {token}',
            'Accept': 'application/json, text/event-stream',
            'Content-Type': 'application/json',
            'MCP-Protocol-Version': '2025-06-18',
        }
        if self.session_id is not None:
            headers['Mcp-Session-Id'] = self.session_id
        connection.request('POST', '/mcp', body, headers)
        response = connection.getresponse()
        data = response.read()
        resp_headers = {k.lower(): v for k, v in response.getheaders()}
        connection.close()
        if return_headers:
            return response.status, data, resp_headers
        return response.status, data

    def rpc(self, method, params=None, request_id=None):
        self.next_id += 1
        message = {'jsonrpc': '2.0', 'id': self.next_id if request_id is None else request_id,
                   'method': method}
        if params is not None:
            message['params'] = params
        status, body, resp_headers = self.post(json.dumps(message), return_headers=True)
        assert status == 200, (status, body)
        if 'mcp-session-id' in resp_headers:
            self.session_id = resp_headers['mcp-session-id']
        return json.loads(body)

    def call(self, tool, request_id=None, **arguments):
        """A tool call's structuredContent (or None for Unit) and isError."""
        result = self.rpc('tools/call', {'name': tool, 'arguments': arguments}, request_id)['result']
        is_error = bool(result.get('isError', False))
        assert len(result['content']) == 1 and result['content'][0]['type'] == 'text', result
        content = result.get('structuredContent')
        if is_error:
            assert content is not None and json.loads(result['content'][0]['text']) == content['error'], result
        elif content is not None:
            assert json.loads(result['content'][0]['text']) == content, result
        else:
            assert result['content'][0]['text'] == 'ok', result
        return content, is_error

    def ok(self, tool, **arguments):
        content, failed = self.call(tool, **arguments)
        assert not failed, (tool, content)
        if content is None:
            return None
        return content['value'] if list(content.keys()) == ['value'] else content

    def job(self, id):
        return self.ok('list', filter=ALL_JOBS, after=int(id) - 1, limit=1)['jobs'][0]

    def every_job(self):
        """Read all pages from `list`."""
        jobs, after, limit = [], 0, 100
        while True:
            page = self.ok('list', filter=ALL_JOBS, after=after, limit=limit)
            jobs += page['jobs']
            if page.get('next') is None:
                return jobs
            after = page['next']

    def stop(self):
        self.process.send_signal(signal.SIGTERM)
        assert self.process.wait(timeout=30) == 0, self.process.stderr.read()
        self.close()

    def kill(self):
        self.process.kill()
        self.process.wait(timeout=30)
        self.close()

    def close(self):
        self.process.stdout.close()
        self.process.stderr.close()


def simulation(binary):
    result = subprocess.run([str(binary), 'test', '--json', f'{FOLDER}/queue-tests.mo'],
                            capture_output=True, text=True, timeout=1800)
    assert result.returncode == 0 and not result.stderr, result
    records = [json.loads(line) for line in result.stdout.splitlines()]
    assert 'mutants' not in records[-1] and 'gates' not in records[-1], records[-1]
    tests = [r for r in records if r['record'] == 'result']
    assert all(r['outcome'] == 'passed' for r in tests), tests
    modules = collections.Counter(r['name'].split('.')[0] for r in tests)
    assert modules == {'JobQueue': JOB_QUEUE_RESULTS, 'QueueTests': QUEUE_TEST_RESULTS,
                       'Main': MAIN_RESULTS + len(SERVICE_CHECKS)}, modules
    assert [r['name'] for r in tests[-len(SERVICE_CHECKS):]] == SERVICE_CHECKS, tests
    assert tests[-1]['kind'] == 'recovery', tests


EXPIRE = '''      after = release(after, job)
    end
  end
  after
end
'''
PLANTED = '''      after = release(after, job)
    end
  end
  return after if (now - t0).in_milliseconds % 60000 == 0
  after.jobs = after.jobs.remove(after.next_id - 1)
  after
end
'''


def restart_fault(binary):
    """A planted fault that loses the newest job only at a restart's startup tick, after the clock
    moved: recovery itself is exact, so only the promise that no job is lost catches it, with a
    short sequence that ends at the restart."""
    with tempfile.TemporaryDirectory(prefix='mo-task-queue-fault-') as directory:
        folder = pathlib.Path(directory)
        for file in pathlib.Path(FOLDER).glob('*.mo'):
            (folder / file.name).write_text(file.read_text())
        source = (folder / 'job-queue.mo').read_text()
        assert source.count(EXPIRE) == 1
        (folder / 'job-queue.mo').write_text(source.replace(EXPIRE, PLANTED))
        result = subprocess.run([str(binary), 'test', '--json', str(folder / 'main.mo')],
                                capture_output=True, text=True, timeout=1800)
        assert result.returncode == 1 and not result.stderr, result
        records = {r['name']: r for r in map(json.loads, result.stdout.splitlines())
                   if r['record'] == 'result'}
        assert records['Main.service.recovery']['outcome'] == 'passed', records
        lost = records['Main.service.promise.1']
        assert lost['outcome'] == 'failed', lost
        actions = [step['action'] for step in lost['steps']]
        assert len(actions) <= 6 and actions[-2:] == ['crash', 'restart'], lost
        assert lost['steps'][-1]['broke'] == 'Main.service.promise.1', lost


def catalog(queue):
    init = queue.rpc('initialize', INITIALIZE['params'])
    assert init['result']['protocolVersion'] == '2025-06-18', init
    assert queue.session_id, 'expected Mcp-Session-Id header on initialize'
    assert queue.post('{"jsonrpc":"2.0","method":"notifications/initialized"}')[0] == 202
    page = queue.rpc('tools/list', None)['result']
    tools = page['tools']
    assert [tool['name'] for tool in tools] == ['submit', 'lease', 'heartbeat', 'acknowledge',
                                                'fail', 'list', 'stats'], tools
    for tool in tools:
        assert 0 < len(tool['description']) <= DESCRIPTION_LIMIT, tool['name']
    schemas = {tool['name']: tool['inputSchema'] for tool in tools}
    lease = {'id': INT, 'attempt': INT}
    for name, properties in (('submit', {'payload': {'type': 'string'}}), ('lease', {}),
                             ('stats', {}),
                             ('heartbeat', lease), ('acknowledge', lease), ('fail', lease)):
        schema = schemas[name]
        assert schema['type'] == 'object' and schema['additionalProperties'] is False, schema
        assert schema['properties'] == properties, schema
        assert sorted(schema.get('required', [])) == sorted(properties), schema
    listing = schemas['list']
    assert sorted(listing['required']) == ['after', 'filter', 'limit'], listing
    assert listing['properties']['after'] == INT and listing['properties']['limit'] == INT, listing
    assert listing['properties']['filter'] == {
        'type': 'string', 'enum': ['all_jobs', 'ready', 'leased', 'done', 'dead']}, listing


def parsed(text):
    return datetime.datetime.fromisoformat(text.replace('Z', '+00:00'))


def lifecycle(queue):
    assert queue.ok('lease') is None
    assert queue.ok('submit', payload='write the runbook') == 1
    before = datetime.datetime.now(datetime.timezone.utc)
    taken = queue.ok('lease')
    after = datetime.datetime.now(datetime.timezone.utc)
    until = taken['state']['leased']['until']
    assert before + datetime.timedelta(minutes=30) - datetime.timedelta(seconds=1) <= parsed(until)
    assert parsed(until) <= after + datetime.timedelta(minutes=30), until
    assert taken == {
        'id': 1, 'payload': 'write the runbook', 'attempts': 1,
        'state': {'leased': {'until': until}}}, taken
    assert queue.ok('heartbeat', id=1, attempt=1) is None
    assert queue.ok('acknowledge', id=1, attempt=1) is None
    assert queue.job(1) == {'id': 1, 'payload': 'write the runbook', 'attempts': 1,
                            'state': 'done'}
    counted = queue.ok('stats')
    assert sorted(counted) == ['dead', 'done', 'leased', 'limit', 'now', 'ready', 'total'], counted
    assert {key: value for key, value in counted.items() if key != 'now'} == {
        'total': 1, 'ready': 0, 'leased': 0, 'done': 1, 'dead': 0, 'limit': 5000}, counted
    page = queue.ok('list', filter='done', after=0, limit=100)
    assert sorted(page) == ['jobs', 'now'] and page.get('next') is None, page
    assert abs(parsed(page['now']) - datetime.datetime.now(datetime.timezone.utc)) < \
        datetime.timedelta(seconds=30), page

    content, failed = queue.call('acknowledge', id=1, attempt=1)
    assert failed and content == {'error': {'not_leased': {'id': 1}}}, content
    content, failed = queue.call('heartbeat', id=9, attempt=1)
    assert failed and content == {'error': {'no_such_job': {'id': 9}}}, content
    content, failed = queue.call('list', filter=ALL_JOBS, after=0, limit=0)
    assert failed and content == {'error': {'bad_page': {'after': 0, 'limit': 0, 'max_limit': 100}}}, content


def size_limits(queue):
    worst = '\x01' * 2048
    job_id = queue.ok('submit', payload=worst)
    longest = '\x01' * 128
    content, failed = queue.call('lease', request_id=longest)
    assert not failed and content['value']['payload'] == worst, content
    content, failed = queue.call('list', request_id=longest, filter=ALL_JOBS,
                                 after=job_id - 1, limit=1)
    assert not failed and content['jobs'][0]['payload'] == worst, content
    assert queue.ok('acknowledge', id=job_id, attempt=1) is None

    content, failed = queue.call('submit', payload='x' * 2049)
    assert failed and content == {'error': {'payload_too_large': {'limit': 2048, 'bytes': 2049}}}, content
    jobs = queue.ok('list', filter=ALL_JOBS, after=0, limit=100)['jobs']

    big_len = (10 << 20) + 64
    with socket.create_connection(('127.0.0.1', queue.port), timeout=30) as sock:
        hdr = (
            f'POST /mcp HTTP/1.1\r\nHost: 127.0.0.1:{queue.port}\r\n'
            f'Authorization: Bearer {TOKEN}\r\nAccept: application/json\r\n'
            f'Content-Type: application/json\r\nContent-Length: {big_len}\r\n'
            f'Connection: close\r\n\r\n'
        ).encode()
        sock.sendall(hdr)
        resp = b''
        while chunk := sock.recv(4096):
            resp += chunk
    assert resp.startswith(b'HTTP/1.1 413'), resp[:200]
    assert queue.ok('list', filter=ALL_JOBS, after=0, limit=100)['jobs'] == jobs


def paging(queue):
    first = queue.ok('submit', payload='x' * 2048)
    for _ in range(9):
        queue.ok('submit', payload='x' * 2048)
    page = queue.ok('list', filter='ready', after=0, limit=5)
    assert [job['id'] for job in page['jobs']][0] == first and len(page['jobs']) == 5, page
    assert page['next'] == page['jobs'][-1]['id'], page


def main():
    binary = pathlib.Path(sys.argv[1]).resolve()
    simulation(binary)
    restart_fault(binary)
    with tempfile.TemporaryDirectory(prefix='mo-task-queue-') as directory:
        data = pathlib.Path(directory)
        queue = Queue(binary, data)
        try:
            catalog(queue)
            lifecycle(queue)
            size_limits(queue)
            paging(queue)
            status, body = queue.post('{"jsonrpc":"2.0","id":4,"method":"tools/list"}', 'WrongCanary42')
            assert status == 401 and b'tools' not in body, (status, body)

            accepted = queue.ok('submit', payload='survive the kill')
            before = queue.every_job()
        except BaseException:
            queue.kill()
            raise
        queue.kill()

        queue = Queue(binary, data)
        try:
            assert queue.every_job() == before
            assert queue.job(accepted)['payload'] == 'survive the kill'
            while True:
                taken = queue.ok('lease')
                assert taken is not None, 'the accepted job was never leased'
                if taken['id'] == accepted:
                    break
            assert taken['payload'] == 'survive the kill', taken
        except BaseException:
            queue.kill()
            raise
        queue.stop()
    print('Task queue: simulation, a restart fault, wire shapes, size limits, paging and recovery '
          'after kill -9 pass')


if __name__ == '__main__':
    main()
