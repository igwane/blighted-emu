# IGW item profiles in Records

The Records page shows a read-only profile above the existing editor when an item is selected. It reads the active world content and displays the catalog information, existing icon if available, producing recipes, ingredient alternatives, loot-table relationships and associated creatures. Loot relationships are potential sources, not guaranteed drops. Prices and quantities describe open buy/sell orders in the selected world, not just the current settlement. Pending edits in the Records editor are not reflected until applied.

Generate the local icon index using the existing item-icons command. The admin service uses its existing configured item-icon directory. No icon files need to be committed to Git.

## Optional model preview

Use only self-contained glTF 2.0 binary (.glb) files you have permission to use. The viewer does not extract game models, download assets, or create missing models. Each server-side model must be a regular file, at most 32 MiB, named after the lower-case item ID (ASCII letters, digits, underscores and hyphens), in the `item-models` directory alongside the configured `item-icons` directory (typically `local-data/content/item-models`). For example, an authorized model for item `ExampleItemT1` would be named `exampleitemt1.glb`. Files can also be opened locally in the browser without uploading them to the server.

The 3D tab uses the existing bundled Three.js r170 with its matching MIT-licensed GLTFLoader and BufferGeometryUtils. Models requiring external files or specialized decoders are not supported. Use the normal authenticated, GM-only Records page. No database migration or external CDN is needed.

The 2D icon and item information remain available without a 3D file.
