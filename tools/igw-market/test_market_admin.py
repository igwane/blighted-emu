import importlib.util
import pathlib
import unittest

spec = importlib.util.spec_from_file_location("market_admin", pathlib.Path(__file__).with_name("market-admin.py"))
admin = importlib.util.module_from_spec(spec)
spec.loader.exec_module(admin)


class DashboardTests(unittest.TestCase):
    def test_empty(self):
        page = admin.render({"totals":{"open_orders":0, "sell_units":0, "buy_units":0,"buy_value_cents":0},
                             "items":[], "orders":[], "merchants":[]})
        self.assertIn("Aucun ordre actif", page)
        self.assertIn("Aucun personnage", page)

    def test_escaping(self):
        page = admin.render({"totals":{"open_orders":1, "sell_units":2, "buy_units":0,"buy_value_cents":0},
             "items":[{"item_id":"<script>", "sell_units":2, "lowest_sell_cents":50, "buy_units":0,"highest_buy_cents":None}],
             "orders":[], "merchants":[]})
        self.assertIn("&lt;script&gt;", page)
        self.assertNotIn("<script>", page)
        self.assertIn("0.50", page)


if __name__ == "__main__":
    unittest.main()
