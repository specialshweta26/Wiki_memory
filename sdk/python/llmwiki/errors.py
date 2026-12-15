class LlmWikiError(Exception):
    """The Memoryx API rejected a call or returned a body this client cannot read."""

    def __init__(self, message: str, status: int | None = None):
        super().__init__(message)
        self.status = status
