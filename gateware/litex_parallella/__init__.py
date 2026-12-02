# SPDX-License-Identifier: BSD-2-Clause
"""Optional eLink gateware for the LiteX Parallella target."""

from .dma import ELinkDMA, ELinkHPDMA
from .elink import EpiphanyELink

__all__ = ["ELinkDMA", "ELinkHPDMA", "EpiphanyELink"]
