class Conflict(Exception):
    pass


class Store:
    def __init__(self, directory, hook=None):
        self.directory = directory
        self.hook = hook

    def begin(self):
        raise NotImplementedError

    def checkpoint(self):
        raise NotImplementedError
