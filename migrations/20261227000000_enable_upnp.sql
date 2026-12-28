/* New in 0.5.0: UPnP port forwarding gets a switch.

   It was always on, outside strict mode: librqbit asks any UPnP gateway on
   the network to forward the listening port, which is what lets peers reach
   a client behind a home router. Defaulting to true keeps that behaviour for
   everyone upgrading; turning it off is for networks where the router should
   not be asked, or the port is forwarded by hand. Strict mode still turns it
   off regardless. */

INSERT INTO setting (key, value, default_value)
SELECT 'libtorrent.enable_upnp', NULL, 'true'
WHERE NOT EXISTS (SELECT 1 FROM setting WHERE key = 'libtorrent.enable_upnp');
