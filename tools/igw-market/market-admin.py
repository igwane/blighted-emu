#!/usr/bin/env python3
"""Read-only local IGW Market dashboard; no browser-side secrets or mutations."""
import argparse
import html
import json
import subprocess
from http.server import BaseHTTPRequestHandler, HTTPServer
from pathlib import Path


def esc(value):
    return html.escape(str(value if value is not None else "—"), quote=True)


def coin(cents):
    return "—" if cents is None else f"{int(cents)/100:.2f}"


def render(data):
    totals = data["totals"]
    rows = []
    for row in data["items"]:
        cells = [row["item_id"], row["sell_units"], coin(row["lowest_sell_cents"]),
                 row["buy_units"], coin(row["highest_buy_cents"])]
        rows.append("<tr>" + "".join(f"<td>{esc(c)}</td>" for c in cells) + "</tr>")
    orders = []
    for row in data["orders"]:
        cells = [row["item_id"], "Vente" if row["kind"] == 1 else "Achat",
                 row["quantity_open"], coin(row["price_cents"]),
                 "IGW" if row["virtual_merchant"] else "Joueur",
                 row["outpost"], row["expires_at"], row["id"]]
        orders.append("<tr>" + "".join(f"<td>{esc(c)}</td>" for c in cells) + "</tr>")
    merchants = data.get("merchants", [])
    merchant_text = "; ".join(
        f'{m["name"]}: {m["id"]}' + (" — éligible" if m["never_played"] and m["sole_character"] else " — non éligible")
        for m in merchants
    ) or "Aucun personnage IGWMarket détecté."
    return f"""<!doctype html><html lang="fr"><head><meta charset="utf-8">
<meta name="viewport" content="width=device-width, initial-scale=1">
<title>IGW Market</title><style>
*{{box-sizing:border-box}}body{{margin:0;background:#f4f6f7;color:#182a36;font:15px system-ui,sans-serif}}
header{{background:#163243;color:white;padding:25px max(24px,calc((100% - 1380px)/2));display:flex;justify-content:space-between;align-items:center;gap:15px}}
header h1{{margin:0;font-size:24px;letter-spacing:-.7px}}a{{color:#23647c}}header a{{color:white;border:1px solid #6f8998;border-radius:6px;padding:8px 14px;text-decoration:none}}
main{{max-width:1380px;margin:auto;padding:28px 20px}}h2{{font-size:19px;margin:26px 0 12px}}
.grid{{display:grid;grid-template-columns:repeat(auto-fit,minmax(170px,1fr));gap:15px}}
.card{{border:1px solid #dfe5e7;border-radius:9px;padding:17px;background:white}}
.card strong{{display:block;font-size:30px;font-weight:650;font-variant-numeric:tabular-nums;margin-top:8px}}
.table{{overflow:auto;background:white;border:1px solid #dfe5e7;border-radius:9px}}
table{{width:100%;border-collapse:collapse;white-space:nowrap;font-size:13px}}th,td{{text-align:left;padding:12px 14px;border-bottom:1px solid #edf0f1}}
th{{color:#4d6270;background:#f8fafb;font-weight:600}}tr:last-child td{{border-bottom:0}}
p{{color:#506470}}.state{{padding:13px 15px;border-left:3px solid #377f91;background:white;overflow-wrap:anywhere}}
</style></head><body><header><h1>IGW Market</h1><a href="/">Actualiser</a></header><main>
<div class="grid">
<div class="card">Ordres ouverts<strong>{esc(totals["open_orders"])}</strong></div>
<div class="card">Unités en vente<strong>{esc(totals["sell_units"])}</strong></div>
<div class="card">Unités recherchées<strong>{esc(totals["buy_units"])}</strong></div>
<div class="card">Valeur des achats (or)<strong>{esc(coin(totals["buy_value_cents"]))}</strong></div>
</div><h2>Marchand virtuel</h2><p class="state">{esc(merchant_text)}</p>
<h2>Marché par ressource</h2><div class="table"><table><thead><tr><th>Article</th><th>Stock vente</th><th>Vente min. (or)</th><th>Demande</th><th>Achat max. (or)</th></tr></thead>
<tbody>{''.join(rows) or '<tr><td colspan="5">Aucun ordre actif.</td></tr>'}</tbody></table></div>
<h2>Derniers ordres ouverts</h2><div class="table"><table><thead><tr>
<th>Article</th><th>Type</th><th>Restant</th><th>Prix (or)</th><th>Origine</th><th>Colonie</th><th>Expiration</th><th>ID</th>
</tr></thead><tbody>{''.join(orders) or '<tr><td colspan="8">Aucun ordre actif.</td></tr>'}</tbody></table></div>
<p>Vue en lecture seule · Jusqu'à 200 articles et ordres ouverts · Administration par la CLI.</p>
</main></body></html>"""


def make_handler(command, root, port):
    class Handler(BaseHTTPRequestHandler):
        def do_GET(self):
            if self.headers.get("Host", "") not in (f"127.0.0.1:{port}", f"localhost:{port}"):
                self.send_error(403)
                return
            if self.path != "/":
                self.send_error(404)
                return
            try:
                result = subprocess.run(command, cwd=root, capture_output=True, text=True,
                                        timeout=20, check=True)
                payload = render(json.loads(result.stdout)).encode("utf-8")
                code = 200
            except (subprocess.SubprocessError, OSError, ValueError, KeyError, TypeError):
                payload = ("<h1>État indisponible</h1><p>Vérifier la commande status dans le terminal "
                           "et l'environnement du serveur.</p>").encode("utf-8")
                code = 503
            self.send_response(code)
            self.send_header("Content-Type", "text/html; charset=utf-8")
            self.send_header("Cache-Control", "no-store")
            self.send_header("Content-Security-Policy", "default-src 'none'; style-src 'unsafe-inline'; frame-ancestors 'none'; base-uri 'none'")
            self.send_header("X-Content-Type-Options", "nosniff")
            self.send_header("Content-Length", str(len(payload)))
            self.end_headers()
            self.wfile.write(payload)

        def do_POST(self):
            self.send_error(405)

    return Handler


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("--root", type=Path, default=Path.cwd())
    parser.add_argument("--config", required=True, help="Fichier sim.toml utilisé par le monde")
    parser.add_argument("--port", type=int, default=8097)
    args = parser.parse_args()
    root = args.root.resolve()
    command = [str(root/"target/release/examples/igw-market"), "--config", args.config, "status"]
    server = HTTPServer(("127.0.0.1", args.port), make_handler(command, root, args.port))
    print(f"IGW Market : http://127.0.0.1:{args.port} (local uniquement)", flush=True)
    try:
        server.serve_forever()
    except KeyboardInterrupt:
        pass
    finally:
        server.server_close()


if __name__ == "__main__":
    main()
