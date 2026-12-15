- AFL cluster journal recovery preserves pending writes when Etcd returns an inconsistent
  single-key response. The private CLI journal worker checks the run's recorded Etcd binding
  against protected host configuration before opening its SQLite writer.
