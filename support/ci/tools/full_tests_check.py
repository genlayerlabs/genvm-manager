#!/usr/bin/env python3
"""
The `full-tests` check run: the required proof that full tests passed on a head.

A push without full tests opens a queued placeholder, so the PR shows what is
missing instead of a failure. Each full run opens its own check run and
completes it, together with any placeholder left on its head; it never touches
another run's check run
"""

import argparse
import json
import os

import ci_lib
import gh_common
from gh_common import repo

NAME = 'full-tests'
ACTIONS_APP = 15368
RESULTS = ('success', 'failure', 'cancelled')
PENDING = {
	'status': 'queued',
	'output[title]': 'Not run',
	'output[summary]': (
		'Comment `/genvm-run-tests` or tick *Force run full tests* on the PR action panel'
	),
}
# every state a dispatched run can wait or run in
LIVE_STATUSES = ('requested', 'waiting', 'pending', 'queued', 'in_progress')


def check_runs(sha: str) -> list[dict]:
	out = gh_common.gh_manager(
		'api',
		'--paginate',
		gh_common.api_path(
			f'repos/{repo()}/commits/{sha}/check-runs',
			check_name=NAME,
			filter='all',
			per_page=100,
		),
		'--jq',
		'.check_runs[] | @json',
	)
	runs = [json.loads(line) for line in out.splitlines()]
	return [run for run in runs if (run.get('app') or {}).get('id') == ACTIONS_APP]


def placeholders(runs: list[dict]) -> list[int]:
	return [
		run['id']
		for run in runs
		if run['status'] != 'completed' and not run.get('external_id')
	]


def fields(values: dict[str, str]) -> list[str]:
	return [arg for key, value in values.items() for arg in ('-f', f'{key}={value}')]


def create(values: dict[str, str]) -> int:
	out = gh_common.gh_manager(
		'api',
		'--method',
		'POST',
		f'repos/{repo()}/check-runs',
		*fields({'name': NAME, **values}),
		'--jq',
		'.id',
		retry=False,
	)
	return int(out)


def update(check_run: int, values: dict[str, str]) -> None:
	gh_common.gh_manager(
		'api',
		'--method',
		'PATCH',
		f'repos/{repo()}/check-runs/{check_run}',
		*fields(values),
	)


def running(sha: str, run_id: str, run_url: str) -> dict[str, str]:
	return {
		'head_sha': sha,
		'status': 'in_progress',
		'external_id': run_id,
		'details_url': run_url,
		'output[title]': 'Running',
		'output[summary]': f'[Workflow run]({run_url})',
	}


def open_check(sha: str, *, full: bool, run_id: str, run_url: str) -> int | None:
	if full:
		return create(running(sha, run_id, run_url))
	# Whatever exists already says more than a placeholder would
	return None if check_runs(sha) else create({'head_sha': sha, **PENDING})


def close_check(
	sha: str, check_run: int | None, *, run_id: str, run_url: str, result: str
) -> list[int]:
	"""
	Complete this run's check run, opening it if `open` never did, and the
	placeholders on its head
	"""
	if check_run is None:
		check_run = create(running(sha, run_id, run_url))
	closed = [check_run, *(p for p in placeholders(check_runs(sha)) if p != check_run)]
	for each in closed:
		update(
			each,
			{
				'status': 'completed',
				'conclusion': result,
				'details_url': run_url,
				'output[title]': result.capitalize(),
				'output[summary]': f'[Workflow run]({run_url})',
			},
		)
	return closed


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


def write_output(name: str, value: str) -> None:
	if path := os.environ.get('GITHUB_OUTPUT'):
		with open(path, 'a') as out:
			print(f'{name}={value}', file=out)


class FullTestsCheck(ci_lib.Tool):
	"""
	Open or complete the `full-tests` check run of a PR head.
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
		close_parser.add_argument('--check-run', type=int)
		close_parser.add_argument('--result', choices=RESULTS, required=True)

	def handler(self, args: argparse.Namespace) -> int:
		gh_common.set_ctx(gh_common.Ctx.from_args(args))
		run_id = os.environ['GITHUB_RUN_ID']
		run_url = f'{os.environ["GITHUB_SERVER_URL"]}/{repo()}/actions/runs/{run_id}'
		if args.operation == 'close':
			close_check(
				args.sha, args.check_run, run_id=run_id, run_url=run_url, result=args.result
			)
			return 0
		if os.environ.get('GITHUB_EVENT_NAME') == 'pull_request':
			try:
				cancel_stale_dispatches(gh_common.pr_number(), args.sha)
			except Exception as error:
				print(f'::warning::could not cancel full runs of older heads: {error}')
		check_run = open_check(
			args.sha, full=args.full == 'true', run_id=run_id, run_url=run_url
		)
		write_output('check_run', '' if check_run is None else str(check_run))
		return 0


COMMANDS = [FullTestsCheck()]
