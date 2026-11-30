- Count committed and interrupted fleet cache writes across registered state roots and retained
  warm keys across cache roots. Exclude Task Store writes while staging a fleet observation.
  Keep serving live and last-known-good observations when a refresh cannot safely be cached.
