# Spécification — Audit 3 : extraction transactionnelle

## Contexte

L'extraction écrit actuellement directement à la destination. Une erreur de
copie ou une entrée refusée plus tard peut laisser un fichier partiel ou
remplacer un original sans possibilité de restauration.

## Objectif

Rendre l'extraction réversible pour ZIP, RAR, 7z et TAR, tout en conservant le
comportement d'écrasement des fichiers existants.

## Critères d'acceptation

1. Chaque fichier est écrit dans un temporaire du dossier de destination,
   flushé, puis renommé à sa destination.
2. Un fichier existant est déplacé vers une sauvegarde avant remplacement.
3. Si une entrée ou l'opération globale échoue, les nouveaux fichiers sont
   supprimés et les originaux sont restaurés en ordre inverse.
4. Si l'opération réussit, les sauvegardes temporaires sont supprimées.
5. Les tests couvrent un échec après un nouveau fichier et un remplacement,
   ainsi que la restauration d'un original et l'absence de résidu temporaire.
6. Les tests de découpe prouvent qu'une partie `.002` existante sans `.001`
   n'est ni écrasée ni supprimée.

## Hors périmètre

- Confirmation visuelle d'écrasement dans l'UI (phase UI).
- Verrouillage contre un attaquant local concurrent changeant les liens pendant
  une opération (durcissement filesystem phase 2).
