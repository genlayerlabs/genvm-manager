#!/usr/bin/env python3
"""
Whether full tests passed on a head, reported twice.

- The `full-tests` commit status is what people read. A push without full tests
	leaves it pending as *Not run*; a full run sets it pending while it runs, then
	to its result. A run only overwrites a status that is not another run's, so a
	superseded run never hides a newer result
- A check run of the same name is what the E2E merge train reads, since it
	cannot read statuses. GitHub files a check run the API creates under an
	arbitrary workflow and its merge box drops it once that workflow reruns, so
	the rulesets' `full-tests` requirement is met in the UI by the status. Each
	full run opens its own check run and completes it
"""

import argparse
import json
import os

import ci_lib
import gh_common
from gh_common import repo

CONTEXT = 'full-tests'
GATE = CONTEXT
NOT_RUN = 'Not run: comment /genvm-run-tests or tick Force run full tests'
# a status has no cancelled state
STATES = {'success': 'success', 'failure': 'failure', 'cancelled': 'error'}
# every state a dispatched run can wait or run in
LIVE_STATUSES = ('requested', 'waiting', 'pending', 'queued', 'in_progress')


def current(sha: str) -> dict | None:
	"""
	The newest `full-tests` status of `sha`; the API lists newest first
	"""
	out = gh_common.gh_manager(
		'api',
		gh_common.api_path(f'repos/{repo()}/commits/{sha}/statuses', per_page=100),
		'--jq',
		f'[.[] | select(.context == "{CONTEXT}")][0] // empty | @json',
	)
	return json.loads(out) if out.strip() else None


def post(sha: str, state: str, description: str, target_url: str = '') -> None:
	fields = ['-f', f'state={state}', '-f', f'context={CONTEXT}']
	fields += ['-f', f'description={description}']
	if target_url:
		fields += ['-f', f'target_url={target_url}']
	gh_common.gh_manager(
		'api', '--method', 'POST', f'repos/{repo()}/statuses/{sha}', *fields
	)


def open_status(sha: str, *, full: bool, run_url: str) -> bool:
	if full:
		post(sha, 'pending', 'Running', run_url)
		return True
	# Whatever exists already says more than *Not run* would
	if current(sha) is not None:
		return False
	post(sha, 'pending', NOT_RUN)
	return True


def close_status(sha: str, *, run_url: str, result: str) -> bool:
	"""
	Report `result` unless a newer run owns the status by now
	"""
	status = current(sha)
	if status is not None and status.get('target_url') not in (None, '', run_url):
		return False
	post(sha, STATES[result], result.capitalize(), run_url)
	return True


def open_gate(sha: str, *, run_id: str, run_url: str) -> int:
	out = gh_common.gh_manager(
		'api',
		'--method',
		'POST',
		f'repos/{repo()}/check-runs',
		'-f',
		f'name={GATE}',
		'-f',
		f'head_sha={sha}',
		'-f',
		'status=in_progress',
		'-f',
		f'external_id={run_id}',
		'-f',
		f'details_url={run_url}',
		'--jq',
		'.id',
		retry=False,
	)
	return int(out)


def close_gate(gate: int, *, run_url: str, result: str) -> None:
	gh_common.gh_manager(
		'api',
		'--method',
		'PATCH',
		f'repos/{repo()}/check-runs/{gate}',
		'-f',
		'status=completed',
		'-f',
		f'conclusion={result}',
		'-f',
		f'output[title]={result.capitalize()}',
		'-f',
		f'output[summary]=[Workflow run]({run_url})',
	)


def stale_dispatches(runs: list[dict], *, pr: str, sha: str) -> list[int]:
	marker = f'(manual, PR #{pr})'
	return sorted(
		{
			run['databaseId']
			for run in runs
			if marker in run['displayTitle'] and run['headSha'] != sha
		}
	)


def cancel_stale_dispatches(pr: str, sha: str) -> None:
	"""
	A push makes full runs of the previous heads pointless
	"""
	runs = []
	for status in LIVE_STATUSES:
		out = gh_common.gh_manager(
			'run',
			'list',
			'--repo',
			repo(),
			'--workflow',
			'queue.yaml',
			'--event',
			'workflow_dispatch',
			'--status',
			status,
			'--limit',
			'100',
			'--json',
			'databaseId,displayTitle,headSha',
		)
		runs += json.loads(out)
	for run in stale_dispatches(runs, pr=pr, sha=sha):
		gh_common.gh_manager(
			'run', 'cancel', str(run), '--repo', repo(), check=False, retry=False
		)


class FullTestsCheck(ci_lib.Tool):
	"""
	Report whether full tests passed on a PR head.
	"""

	def name(self) -> str:
		return 'full-tests-check'

	def add_to(self, parser: argparse.ArgumentParser) -> None:
		gh_common.add_args(parser, executor_repo=False, head_ref=False)
		parser.add_argument('--sha', required=True)
		operations = parser.add_subparsers(dest='operation', required=True)
		open_parser = operations.add_parser('open')
		open_parser.add_argument('--full', choices=('true', 'false'), required=True)
		close_parser = operations.add_parser('close')
		close_parser.add_argument('--result', choices=tuple(STATES), required=True)
		close_parser.add_argument(
			'--gate', type=int, help='check run `open` created; opened here if absent'
		)

	def handler(self, args: argparse.Namespace) -> int:
		gh_common.set_ctx(gh_common.Ctx.from_args(args))
		run_id = os.environ['GITHUB_RUN_ID']
		run_url = f'{os.environ["GITHUB_SERVER_URL"]}/{repo()}/actions/runs/{run_id}'
		if args.operation == 'close':
			gate = args.gate or open_gate(args.sha, run_id=run_id, run_url=run_url)
			close_gate(gate, run_url=run_url, result=args.result)
			if not close_status(args.sha, run_url=run_url, result=args.result):
				print('a newer run owns full-tests; leaving its status')
			return 0
		if os.environ.get('GITHUB_EVENT_NAME') == 'pull_request':
			try:
				cancel_stale_dispatches(gh_common.pr_number(), args.sha)
			except Exception as error:
				print(f'::warning::could not cancel full runs of older heads: {error}')
		full = args.full == 'true'
		open_status(args.sha, full=full, run_url=run_url)
		if full:
			gate = open_gate(args.sha, run_id=run_id, run_url=run_url)
			if path := os.environ.get('GITHUB_OUTPUT'):
				with open(path, 'a') as out:
					print(f'gate={gate}', file=out)
		return 0


COMMANDS = [FullTestsCheck()]
