"""Programmatic Python SDK for Agentic Research OS."""
from .client import ArosClient, LocalServiceConfig, discover_local_service
from .fetch import download, fetch

__all__ = [
    "ArosClient",
    "LocalServiceConfig",
    "discover_local_service",
    "download",
    "fetch",
]
