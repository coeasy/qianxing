from __future__ import annotations

import unittest
from copy import deepcopy

from tools.generate_capability_catalog import validate_runtime_execution_scope_alignment

RUNTIME_SOURCE = """
enum VenueOrderType { Market, Limit, Trigger, StopLoss, TakeProfit, Trailing }
const MARKET_AND_LIMIT: &[VenueOrderType] = &[
    VenueOrderType::Market,
    VenueOrderType::Limit,
];
const CCXT_ORDER_TYPES: &[VenueOrderType] = &[
    VenueOrderType::Market,
    VenueOrderType::Limit,
    VenueOrderType::Trigger,
    VenueOrderType::StopLoss,
    VenueOrderType::TakeProfit,
    VenueOrderType::Trailing,
];
pub const BINANCE_SPOT_VENUE_CAPABILITIES: VenueCapabilities = VenueCapabilities {
    order_types: MARKET_AND_LIMIT,
};
pub const CCXT_PROCESS_VENUE_CAPABILITIES: VenueCapabilities = VenueCapabilities {
    order_types: CCXT_ORDER_TYPES,
};
"""

ADAPTER_SOURCES = {
    "BinanceSpotVenue": """
impl Venue for BinanceSpotVenue {
    fn capabilities(&self) -> &'static qx_zhenlu::venue_capabilities::VenueCapabilities {
        &qx_zhenlu::venue_capabilities::BINANCE_SPOT_VENUE_CAPABILITIES
    }
}
""",
    "CcxtProcessVenue": """
impl Venue for CcxtProcessVenue {
    fn capabilities(&self) -> &'static qx_zhenlu::venue_capabilities::VenueCapabilities {
        &qx_zhenlu::venue_capabilities::CCXT_PROCESS_VENUE_CAPABILITIES
    }
}
""",
}


def product_matrix() -> dict[str, object]:
    return {
        "venues": [
            {
                "name": "BinanceSpotVenue",
                "impl": "crates/qx-adapter/src/binance.rs",
                "execution_scopes": [
                    {"order_shapes": [{"order_type": "market"}, {"order_type": "limit"}, {"order_type": "oco"}]}
                ],
            },
            {
                "name": "CcxtProcessVenue",
                "impl": "crates/qx-adapter/src/ccxt.rs",
                "execution_scopes": [
                    {
                        "order_shapes": [
                            {"order_type": "market"},
                            {"order_type": "limit"},
                            {"order_type": "trigger"},
                            {"order_type": "stop_loss"},
                            {"order_type": "take_profit"},
                            {"order_type": "trailing"},
                            {"order_type": "oco"},
                        ]
                    }
                ],
            },
        ]
    }


class RuntimeCapabilityAlignmentTests(unittest.TestCase):
    def test_scalar_order_gates_match_product_scopes_and_keep_oco_separate(self) -> None:
        validate_runtime_execution_scope_alignment(product_matrix(), RUNTIME_SOURCE, ADAPTER_SOURCES)

    def test_runtime_order_type_missing_from_matrix_is_rejected(self) -> None:
        matrix = product_matrix()
        ccxt_scope = matrix["venues"][1]["execution_scopes"][0]
        ccxt_scope["order_shapes"] = [
            shape for shape in ccxt_scope["order_shapes"] if shape["order_type"] != "trailing"
        ]
        with self.assertRaisesRegex(ValueError, "missing_from_matrix=.*trailing"):
            validate_runtime_execution_scope_alignment(matrix, RUNTIME_SOURCE, ADAPTER_SOURCES)

    def test_one_product_scope_cannot_hide_a_runtime_order_type_gap(self) -> None:
        matrix = product_matrix()
        ccxt_scopes = matrix["venues"][1]["execution_scopes"]
        ccxt_scopes.append(deepcopy(ccxt_scopes[0]))
        ccxt_scopes[1]["order_shapes"] = [
            shape for shape in ccxt_scopes[1]["order_shapes"] if shape["order_type"] != "trailing"
        ]
        with self.assertRaisesRegex(ValueError, r"CcxtProcessVenue\.execution_scopes\[1\].*trailing"):
            validate_runtime_execution_scope_alignment(matrix, RUNTIME_SOURCE, ADAPTER_SOURCES)

    def test_matrix_order_type_missing_from_runtime_gate_is_rejected(self) -> None:
        source = RUNTIME_SOURCE.replace("VenueOrderType::Trailing,", "")
        with self.assertRaisesRegex(ValueError, "missing_from_runtime=.*trailing"):
            validate_runtime_execution_scope_alignment(product_matrix(), source, ADAPTER_SOURCES)

    def test_adapter_wiring_must_use_its_registered_runtime_gate(self) -> None:
        adapter_sources = dict(ADAPTER_SOURCES)
        adapter_sources["BinanceSpotVenue"] = adapter_sources["BinanceSpotVenue"].replace(
            "BINANCE_SPOT_VENUE_CAPABILITIES", "CCXT_PROCESS_VENUE_CAPABILITIES"
        )
        with self.assertRaisesRegex(ValueError, "adapter must wire exactly BINANCE_SPOT_VENUE_CAPABILITIES"):
            validate_runtime_execution_scope_alignment(product_matrix(), RUNTIME_SOURCE, adapter_sources)

    def test_new_runtime_adapter_requires_a_product_matrix_binding(self) -> None:
        matrix = product_matrix()
        matrix["venues"].append(
            {"name": "NewVenueAdapter", "impl": "new/venue.rs", "execution_scopes": [{"order_shapes": []}]}
        )
        with self.assertRaisesRegex(ValueError, "not bound to runtime capability gates"):
            validate_runtime_execution_scope_alignment(matrix, RUNTIME_SOURCE, ADAPTER_SOURCES)

    def test_runtime_adapter_requires_a_product_matrix_row(self) -> None:
        matrix = product_matrix()
        matrix["venues"] = [row for row in matrix["venues"] if row["name"] != "CcxtProcessVenue"]
        with self.assertRaisesRegex(ValueError, "missing product matrix rows.*CcxtProcessVenue"):
            validate_runtime_execution_scope_alignment(matrix, RUNTIME_SOURCE, ADAPTER_SOURCES)


if __name__ == "__main__":
    unittest.main()
