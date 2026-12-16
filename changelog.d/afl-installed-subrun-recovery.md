- AFL binds eligible reads delegated to explicitly pinned child workflows even when the root does
  not call them. Installed status and resume accept the returned child ID through its parent
  handoffs.
- AFL reconstructs the root's remaining active allowance across nested suspension and restart
  while enforcing its total wall deadline.
