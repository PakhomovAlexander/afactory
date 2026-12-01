- Direct cluster Tasks can recover completed compute from the worker's native journal if the
  process stops before the candidate checkpoint is saved, preserving the original token
  reservation and continuing to the Gate.
