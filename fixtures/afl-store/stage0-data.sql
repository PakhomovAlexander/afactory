INSERT INTO runs VALUES ('closed', 'pin-closed', X'0102'), ('current', 'pin-current', X'0304');
INSERT INTO checkpoints VALUES ('closed', 'fk1:done', X'1213'), ('current', 'fk1:begin', X'1421');
INSERT INTO effects VALUES
    ('authority', 'completed', 'completed-idem', 'closed', 'fk1:send', 'example.op@1', X'7B7D', 'completed', X'74727565'),
    ('authority', 'pending', 'pending-idem', 'current', 'fk1:send', 'example.op@1', X'7B7D', 'ambiguous', NULL);
INSERT INTO decisions VALUES
    ('closed', 'fk1:approve', 'approve', 'used', 1000, 'yes', 'example.op@1', X'7B7D', 0),
    ('current', 'fk1:approve', 'approve', 'revoked', 1000, 'yes', 'example.op@1', X'7B7D', 1),
    ('current', 'fk1:approve', 'approve', 'unused', 1100, 'yes', 'example.op@1', X'7B7D', 0);
INSERT INTO decision_uses VALUES ('used-receipt', 'closed', 'fk1:approve', 'approve', 'used', 'authority', 'completed');
