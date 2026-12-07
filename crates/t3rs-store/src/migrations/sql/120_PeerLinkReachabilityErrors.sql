UPDATE peer_environment_links SET last_error = NULL
WHERE last_error LIKE '% did not answer%'
  OR last_error LIKE 'Transport error (%'
  OR last_error LIKE 'Transport: %'
  OR last_error LIKE 'Operation timed out after %'
