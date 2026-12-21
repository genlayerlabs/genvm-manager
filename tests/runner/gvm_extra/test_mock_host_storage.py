from gvm_extra.mock_host import MockStorage
from origin import public_abi
from origin.calldata import Address

ACCOUNT = Address('0x1111111111111111111111111111111111111111')
SLOT = bytes(32)
View = public_abi.StorageView


def _read(storage: MockStorage, view: View) -> bytes:
	return storage.read(ACCOUNT, SLOT, 0, 3, view)


def test_views_agree_until_finalized_is_pinned():
	storage = MockStorage()
	storage.write(ACCOUNT, SLOT, 0, b'old')
	for view in View:
		assert _read(storage, view) == b'old'


def test_views_diverge_after_pin():
	storage = MockStorage()
	storage.write(ACCOUNT, SLOT, 0, b'old')
	storage.pin_finalized()
	storage.write(ACCOUNT, SLOT, 0, b'new')
	assert _read(storage, View.LATEST_FINALIZED) == b'old'
	assert _read(storage, View.LATEST_DECIDED) == b'new'


def test_default_reads_the_decided_view():
	storage = MockStorage()
	storage.write(ACCOUNT, SLOT, 0, b'old')
	storage.pin_finalized()
	storage.write(ACCOUNT, SLOT, 0, b'new')
	assert _read(storage, View.DEFAULT) == _read(storage, View.LATEST_DECIDED)


def test_finalized_read_of_untouched_slot_is_zero():
	storage = MockStorage()
	storage.pin_finalized()
	storage.write(ACCOUNT, SLOT, 0, b'new')
	assert _read(storage, View.LATEST_FINALIZED) == bytes(3)
