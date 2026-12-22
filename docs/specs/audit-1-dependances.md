# Spécification — Audit 1 : dépendances et reproductibilité

## Décisions

- **npm** est le gestionnaire de paquets de référence ; `package-lock.json` est
  celui utilisé par la CI. Le lockfile pnpm non suivi n'est pas modifié.
- Node est contraint à `^22.22.2 || ^24.15.0 || >=26.0.0`, conformément aux
  engine de `jsdom` et des autres dépendances de développement.
- Les mises à jour sont ciblées ; aucune mise à jour globale de `Cargo.lock`
  n'est acceptée sans revue séparée.
- `sevenz-rust` est remplacé par `sevenz-rust2` 0.29.0, fork maintenu qui
  corrige les traversées de chemins et expose le chiffrement de l'en-tête.
- Le budget d'extraction utilise `rustix =1.1.6` sous Unix et
  `windows-sys =0.61.2` sous Windows, déjà présents dans le lockfile. Ces
  versions épinglées sont maintenues par Bytecode Alliance et Microsoft ;
  l'audit RustSec ne remonte aucun nouvel avis pour elles.

## Vérifications

1. `npm audit` ne remonte aucune vulnérabilité.
2. `cargo audit` ne remonte aucune vulnérabilité ; les versions yanked de
   `serde` et `pin-project-lite` sont mises à jour.
3. `npm run build`, `npm run lint`, `npm run test` et `cargo test` passent.
4. Les round-trips 7z clairs/chiffrés et la vérification de l'en-tête chiffré
   restent couverts.

## Exceptions à revoir avant release

Les avertissements restants concernent des dépendances transitives Tauri/GTK
(`chrono`, `proc-macro-error`, `zbus_names`, `zvariant`, `zvariant_derive` et
`glib`). Ils ne sont pas des vulnérabilités confirmées dans le code de
LibreRAR, mais l'avertissement `glib` « unsound » doit faire l'objet d'une
revue séparée lors d'une migration Tauri/GTK ; il ne doit pas être masqué par
une ignore globale dans le CI.
