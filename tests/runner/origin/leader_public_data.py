import collections.abc
from dataclasses import dataclass
from typing import Self

from . import calldata as gvm_calldata


@dataclass
class LeaderPublicData:
	nondet_block_outputs: list[bytes]

	def encode(self) -> bytes:
		return gvm_calldata.encode({'nd_outs': self.nondet_block_outputs})

	@classmethod
	def decode(cls, encoded: collections.abc.Buffer) -> Self:
		decoded = gvm_calldata.decode(bytes(encoded))
		if not isinstance(decoded, dict) or decoded.keys() != {'nd_outs'}:
			raise ValueError('invalid leader public data')
		outputs = decoded['nd_outs']
		if not isinstance(outputs, list):
			raise ValueError('invalid leader public data')
		nd_outs = [output for output in outputs if isinstance(output, bytes)]
		if len(nd_outs) != len(outputs):
			raise ValueError('invalid leader public data')
		return cls(nd_outs)


def encode(value: LeaderPublicData) -> bytes:
	return value.encode()


def decode(encoded: collections.abc.Buffer) -> LeaderPublicData:
	return LeaderPublicData.decode(encoded)
