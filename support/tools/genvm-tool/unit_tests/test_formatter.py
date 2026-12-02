"""The text log renders small values inline."""

import io

from genvm_tool import formatter


def _render(**kv) -> str:
	out = io.StringIO()
	formatter.TextFormatter(formatter.NoLockTextIO(out)).put('topic', **kv)
	return out.getvalue()


def test_empty_mapping_renders_as_braces():
	assert _render(value={}) == 'topic\n  value: {}\n'


def test_empty_list_renders_as_brackets():
	assert _render(value=[]) == 'topic\n  value: []\n'


def test_unsized_iterable_does_not_crash():
	assert _render(value=iter(())).startswith('topic\n  value: <tuple_iterator object')
