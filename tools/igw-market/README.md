# IGW Market — prototype V1

Assistant de gestion du marché d'un monde privé. Aucun bot connecté, aucun patch du
serveur en cours d'exécution, aucune migration de base de données.

- `status` : indicateurs, offres, prix et identifiant du marchand (lecture seule).
- `site` : identifiant natif d'une colonie à partir de ses coordonnées dans le monde.
- `plan` : propositions de réapprovisionnement, sans écriture.
- `apply --confirm` : publication limitée via la transaction native `nw_db::post_order`.
- `cancel UUID --confirm` : annule uniquement un ordre du marchand configuré.
- Dashboard HTTP local en lecture seule, sans dépendance Python externe.

## 1. Installation sans changer le serveur en cours

Depuis le dépôt, sur le serveur de test. Utiliser **le même fichier de configuration sim**
que le processus du monde, pas celui de client-bot. Exemple ci-dessous à adapter :

```bash
cd /home/newworld/blighted-emu
find config local-data -iname '*sim*.toml'
cargo build --locked --release -p sim --example igw-market
cargo test --locked -p sim --lib igw_market::tests
python3 tools/igw-market/test_market_admin.py
cp -n tools/igw-market/igw-market.example.json local-data/igw-market.json
chmod 600 local-data/igw-market.json

# Charger les secrets déjà utilisés par le serveur (adapter le chemin si nécessaire).
set -a
source local-data/m3-test.env
set +a
SIM_CONFIG=config/sim.toml  # Remplacer par la configuration du processus sim actif.
market() { target/release/examples/igw-market --config "$SIM_CONFIG" "$@"; }
market status
```

Ne pas afficher les secrets ni les placer dans Git. Si la variable de mot de passe manque,
vérifier le champ `world_database_password_env` du fichier sim. Ne pas utiliser une base
de test par erreur. Les actions de lecture peuvent être exécutées indépendamment du
gestionnaire de stock.

## 2. Dashboard natif (recommandé)

Le menu **Market** est intégré dans `blighted-admin` à l'adresse `/market`, avec la
même session HTTPS et la connexion de `[staff]` au monde. Les données nécessitent
un rang Game Master ou Head Admin. Aucune configuration supplémentaire lorsque
Staff fonctionne déjà. Recompiler le binaire `blighted-admin` (`cargo build --locked
--release -p blighted-admin`) et redémarrer uniquement le processus de l'admin
selon la procédure habituelle. Les GM consultent le marché ; les Head Admin peuvent
créer le marchand, enregistrer les règles, simuler, publier et annuler ses ordres.

### Mise en service depuis l’interface

1. Faire une sauvegarde de la base globale ET de la base du monde ; vérifier la page Staff.
2. Connecté comme Head Admin, ouvrir le menu Market. Saisir une raison d'audit et cliquer
   **Create locked merchant**. Le compte créé est définitivement banni et dépourvu de
   mot de passe et de login Discord. Le nom IGWMarket est réservé globalement.
   L'opération ne publie aucun ordre et désactive la publication.
3. Choisir la colonie, garder au départ les plafonds proposés, sélectionner les ressources
   éligibles dans le catalogue déroulant (les articles non éligibles sont refusés), puis
   **Save configuration**. Les prix sont exprimés en centimes de pièce.
4. **Preview replenishment** ne fait aucune écriture. Avant une publication de test,
   cocher **Allow virtual issuance**, enregistrer puis refaire la prévisualisation.
   **Publish preview** vérifie que le plan et ses paramètres sont toujours identiques,
   demande confirmation et journalise l'acteur. Toute erreur peut néanmoins suivre
   une publication partielle : toujours contrôler les ordres dans ce cas.
5. Les achats sont désactivés par défaut. La création du marchand et les ordres sont
   deux opérations distinctes. Ne jamais donner de login à ce compte. Ne pas supprimer
   celui-ci, ne pas retirer ses éventuelles livraisons. En cas d'échec de création dans la
   base du monde, un compte global verrouillé orphelin peut subsister.

Les contrôles web ne démarrent pas encore de timer. Une fois la première transaction
validée en jeu, on pourra automatiser le cycle en suivant la section 5.

### Dashboard Python autonome (facultatif)

Le terminal qui lance le dashboard doit avoir chargé les variables d'environnement :

```bash
python3 tools/igw-market/market-admin.py --config "$SIM_CONFIG" --port 8097
```

Depuis le PC (avec une connexion SSH fonctionnelle au serveur) :

```bash
ssh -N -L 8097:127.0.0.1:8097 <utilisateur>@IGW-BB8
```

Puis ouvrir [http://127.0.0.1:8097](http://127.0.0.1:8097). Le bind est volontairement
limité à localhost. Ne pas le mettre sur Internet et ne pas le publier via un proxy non
authentifié. La page affiche jusqu'à 200 lignes, les totaux portent sur le monde entier.

## 3. Préparer le fournisseur virtuel (facultatif)

1. Faire une sauvegarde PostgreSQL de **la base du monde** avant les premières écritures.
2. Sur un compte distinct, créer un personnage appelé exactement `IGWMarket`, seul
   personnage de ce compte dans le monde. Ne jamais le faire entrer en jeu. Si votre
   client entre automatiquement dans le monde à la création, **ne pas contourner le
   contrôle** ; il faudra une création par l'API native adaptée à votre version.
3. `market status` retourne son UUID et son éligibilité. Copier l'UUID dans `merchant_id`
   dans `local-data/igw-market.json`.
4. Repérer l'hôtel de vente d'une colonie désirée. L'identifiant `outpost` d'un ordre
   existant apparaît dans status ; sinon exécuter `market site --x X --y Y` à partir
   des coordonnées monde en mètres de cette colonie (moins de 100 m de son centre).
   Copier la valeur entre guillemets dans `outpost`.
5. `market plan` vérifie les articles et la colonie à partir des données locales
   et présente les propositions. L'exemple ne fournit qu'une ressource brute : FlintT1.
   20 centimes = 0,20 pièce. Ajouter d'autres IDs **validés** dans le catalogue local
   au besoin. Le prototype rejette les articles autres que les ressources brutes tier 1.
6. Si le résultat est correct, modifier `allow_virtual_issuance` à `true`, puis
   exécuter une première fois `market apply --confirm`. Vérifier dans le jeu et dans
   `market status`. Les achats restent désactivés tant que `enable_buy_orders` vaut false.

## 4. Règles et limites

Le stock visé est celui des offres ouvertes actives **du monde entier**, pas seulement
du marchand. La V1 ne publie pas d'ordre additionnel si le marchand possède déjà un ordre
ouvert du même type et du même article. Un verrou PostgreSQL sérialise les écritures
du gestionnaire. Les plafonds roulants sur les 24 dernières heures comptent les quantités
postées, même annulées ou expirées, tant que les contrats restent en base. Les limites
codées sont 200 unités vendues mises en vente, 50 pièces d'or engagées dans les achats,
20 ordres ouverts et 20 règles maximum. Les plafonds configurés sont plus faibles par défaut.
La quantité cible d'un article ne peut pas dépasser 100.

La V1 publie les ordres à prix fixes ; aucun prix dynamique. Seuls les frais de
publication nuls sont pris en charge. La taxe de transaction du jeu reste celle de
la configuration du monde. Aucun changement de tables, d'équipement ou de monnaies
par requête SQL directe. Le traitement natif des expirations et transactions reste
responsable des livraisons.

**Important :** cette extension injecte un stock virtuel et, si les achats sont activés,
un budget d'achat virtuel via le mécanisme de transaction natif (sans CharacterSave).
Il ne s'agit pas de ressources réellement collectées par des bots. Les recettes,
achats et retours du marchand peuvent s'accumuler en livraisons : ne jamais se connecter
à ce compte ni encaisser les livraisons, et ne pas supprimer son personnage. Aucun
autre personnage ne doit être utilisé. Test sur monde privé uniquement. Le contrôle
local vérifie le nom, l'UUID, l'absence de position sauvegardée et le fait que le compte
n'a qu'un personnage dans ce monde ; il ne remplace pas une interdiction de connexion.
Les ordres sont publiés individuellement : en cas d'erreur partielle, contrôler le status
avant de relancer. Le verrou ne bloque pas les transactions des joueurs ; le stock réel
peut évoluer entre la préparation et la publication.

## 5. Arrêt et automatisation

Par défaut aucun cron ni service n'est installé. Pour désactiver l'approvisionnement,
remettre `allow_virtual_issuance` à false et arrêter toute éventuelle tâche périodique.
Les ordres déjà ouverts continuent normalement jusqu'à expiration ; on peut annuler les
ordres du marchand avec `market cancel UUID --confirm`. Les transactions effectuées
ne sont pas annulées rétroactivement.

Après validation manuelle, on pourra lancer `apply --confirm` via un timer systemd
tous les 15 minutes avec les mêmes variables et la même configuration, sans bots connectés.
Ne pas activer ce timer avant d'avoir vérifié les premières ventes et les sauvegardes.

## État de validation

Prototype écrit sur la base des API du fork. Tests Python du rendu exécutés ; compilation
Rust et intégration à la base **à effectuer sur votre installation**. Ne pas activer la
publication avant que la compilation, les tests Rust, le status et le plan aient réussi.
