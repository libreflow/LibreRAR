# Spécification — Audit 4/5 : durcissement des lectures et écritures

## Objectif

Fermer les cas limites confirmés tout en conservant les formats pris en charge.
Le contrat IPC autorise les chemins natifs absolus des dialogues Tauri avec la
validation explicite convenue avec le mainteneur ; les entrées d'archive restent
relatives et passent par `safe_join`.

## Critères d'acceptation

1. Les séparateurs d'entrées sont normalisés avant la jointure filesystem, sur
   Unix comme sur Windows ; les doublons lexicalement équivalents sont refusés.
2. La lecture d'un aperçu ne dépasse jamais `PREVIEW_MAX_BYTES` en mémoire,
   même si la taille déclarée est fausse. Pour RAR, dont la crate n'expose pas
   de flux borné, un fichier temporaire privé est vérifié puis lu avec cette
   borne et supprimé ; aucune écriture n'est faite dans la destination.
3. La création ZIP, 7z, TAR, les volumes et l'export SHA-256 refusent toute
   destination déjà présente, y compris un lien cassé, et utilisent une
   création exclusive pour éviter d'écraser une destination apparue entre deux
   vérifications. Les parents des destinations IPC sont canonicalisés.
4. Le registre d'opérations ne perd pas une annulation concurrente et ne laisse
   pas de jeton ou de budget après la fin d'une opération.
5. Une découpe d'un fichier vide produit une partie `.001` vide ; une suite de
   volumes avec un trou, une partie orpheline ou une partie demandée absente est
   refusée. La base doit conserver un format compatible avec la source.
6. Les sources non régulières (FIFO, périphériques, liens) et les noms de
   source non portables sont refusés avant compression ; les collisions du plan
   sont détectées.
7. L'extraction dispose d'un budget d'octets basé sur l'espace disponible. Les
   copies consomment la taille réelle ; RAR vérifie la taille déclarée avant
   l'appel natif puis consomme la taille réellement écrite. Un quota de 100 000
   entrées borne aussi les archives de fichiers vides. Le rollback supprime
   aussi les dossiers nouvellement créés et refuse les liens temporaires RAR.
8. Les checksums et exports refusent les fichiers dont le format n'est pas une
   archive prise en charge.
9. Les tests Cargo couvrent ces cas et les commandes build, lint, tests,
   Clippy et audits restent vertes.
10. La création 7z passe ses sources et sa destination, et TAR sa destination,
    par un adaptateur `Read`/`Write`/`Seek` qui vérifie l'annulation avant et
    après chaque opération. Le parcours du plan de sources est également
    annulable. Une
    erreur native survenue après une demande d'annulation est renvoyée comme
    `Cancelled`, et toute archive partielle est supprimée. L'erreur I/O n'utilise
    pas `Interrupted`, que `write_all` et `read_to_end` réessaieraient en boucle.
11. Les callbacks 7z utilisent `EntryDecision::Stop` sur erreur ou annulation et
    conservent la première erreur. Les totaux ZIP/RAR/7z connus sont bornés à
    100 000 entrées avant traitement ; le prépass RAR ne peut pas accumuler une
    entrée supplémentaire au-delà de cette limite. Les erreurs natives de format
    ou de CRC ne sont pas converties en mot de passe ; seules les erreurs
    `InvalidData` ou `UnexpectedEof` ambiguës avec mot de passe peuvent encore
    être classées `PasswordRequired`.
12. Toute partie de volume non régulière est refusée, même si la partie demandée
    existe. Le test d'intégrité TAR refuse aussi les doublons comme le listing et
    l'extraction. Les entrées TAR GNU sparse/contigues sont lues comme fichiers
    réguliers, sans accepter les liens ou périphériques.

## Limites restant à traiter avant release

- Un seul appel natif RAR/7z/TAR ne peut pas être interrompu *à l'intérieur*
  d'une lecture, d'une compression ou d'une écriture bloquante. L'adaptateur
  d'I/O et le parcours du plan réduisent la fenêtre de création 7z/TAR entre les
  opérations ; la lecture native d'une source TAR via `append_file` et
  l'annulation entre les entrées/blocs restent des limites. Le pool ZIP utilise
  `recv_timeout`, mais une écriture filesystem bloquante peut encore retarder
  la fin de l'opération.
- L'extraction et l'aperçu RAR passent par `unrar::extract_to`, sans flux de
  sortie borné. Le budget et le cap de l'aperçu sont vérifiés avant/après
  l'appel natif, mais une entrée malformée peut encore écrire davantage sur le
  disque temporairement avant le rollback ; une fixture malformée et un fork ou
  un processus natif avec limite sont nécessaires pour une garantie complète.
- Le format 7z ne permet pas toujours de distinguer un mauvais mot de passe d'une
  charge utile corrompue produisant la même erreur `InvalidData` ou
  `UnexpectedEof`. Les erreurs natives de format/CRC sont préservées ; ce
  fallback ambigu reste documenté.
- Les alias Windows (ADS, noms réservés, points/espaces finaux) et la CI
  Windows/Linux/macOS doivent être validés sur les plateformes concernées.
- Le verrouillage contre un attaquant local changeant les liens pendant une
  opération (race filesystem) reste hors périmètre.
- L'avertissement RustSec `glib` (`unsound`, transitif) reste à réexaminer avant
  release ; les six avertissements transitifs de `cargo audit` sont documentés.
