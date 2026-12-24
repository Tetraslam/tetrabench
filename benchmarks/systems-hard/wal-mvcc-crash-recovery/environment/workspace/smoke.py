from tempfile import TemporaryDirectory
from store import Store

with TemporaryDirectory() as directory:
    db = Store(directory)
    reader = db.begin()
    writer = db.begin()
    writer.put('status', 'live')
    assert writer.commit() == 1
    assert db.checkpoint() == 1
    assert reader.get('status') is None
    reader.abort()
    del db
    assert Store(directory).begin().get('status') == 'live'
