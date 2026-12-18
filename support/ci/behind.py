#!/usr/bin/env python3
"""
How far behind its base a PR head is, measured with the compare API.

Used by `tools/rebase_watch.py`, the advisory sweep that re-evaluates PRs when
their BASE moves. Needs no checkout, and a fork PR resolves exactly as a branch
PR does.
"""

import json

import gh_common


def behind_by_api(repo: str, base: str, head_sha: str, token: str | None = None) -> int:
	"""
	Commits in `base` that `head_sha` does not contain, via the compare API.

	Compares by sha rather than by `owner:branch`, so a fork PR resolves exactly
	as a branch PR does — GitHub keeps every PR head in the base repo. Needs no
	checkout of the PR head.
	"""
	return json.loads(
		gh_common.gh(
			'api',
			f'repos/{repo}/compare/{base}...{head_sha}',
			'--jq',
			'.behind_by',
			token=token,
		).stdout
	)
