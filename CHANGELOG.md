# Changelog

All notable changes to this project will be documented in this file.

## [0.6.0] - 2026-12-05

### Features

- [**breaking**] Upgrade to tokio-tungstenite 0.30([1bc18a8](https://github.com/zheylmun/socketeer/commit/1bc18a8bd8117ec875ed5e0df88852fb1cc98ded))
- [**breaking**] Report why a connection ended with CloseReason([dbc6d32](https://github.com/zheylmun/socketeer/commit/dbc6d3202a8ee88f62dd7be9ffd8ed816a6fe6fe))
- [**breaking**] Configure keepalives with a Keepalive value([009ab54](https://github.com/zheylmun/socketeer/commit/009ab54092fa5ec62ad0ab6b9da27d69dd0cbb1d))
- Detect half-open links with a keepalive timeout([678755c](https://github.com/zheylmun/socketeer/commit/678755c4b01a23ffc285c74c932ef0d987c9831d))
- Refuse sends after this side's close([6f6ce6e](https://github.com/zheylmun/socketeer/commit/6f6ce6ec1f0691a4624b05d36f8d957573bfc5d3))
- [**breaking**] Drive the socket loop from one select!, and bound every close([2d6813d](https://github.com/zheylmun/socketeer/commit/2d6813d3844b3ce98a4001cd4fb0edccf5a86755))
- [**breaking**] Report a close the peer leaves unanswered, and return every close at its end([bff7b08](https://github.com/zheylmun/socketeer/commit/bff7b089ace36a32e021dcffe92ba7b09eb4d3f9))
- Close with a Close frame of your own, waiting for the answer([f839e1e](https://github.com/zheylmun/socketeer/commit/f839e1e3d14161600bdf917c7cd00394548b706c))
- [**breaking**] Carry the peer's answer on CloseReason::Local([a498fcb](https://github.com/zheylmun/socketeer/commit/a498fcbf78336e92bd7a2b5cc5d350686053f24b))
- [**breaking**] Return data messages from raw receives and hand them to decode([e4f6f03](https://github.com/zheylmun/socketeer/commit/e4f6f03423d30f95125db2587ec95447f7def956))
- [**breaking**] Give codecs errors of their own([346cc67](https://github.com/zheylmun/socketeer/commit/346cc671b09863f42d1aea3bf5532571cd8c5779))
- [**breaking**] Return SendError and RecvError from typed sends and receives([bd49334](https://github.com/zheylmun/socketeer/commit/bd493341bce85bfbf3b131ff73b8166ea8bbf09f))
- [**breaking**] Refuse sends during this side's close with an error of their own([02f45f1](https://github.com/zheylmun/socketeer/commit/02f45f10226b113673f8f1726bcd3f25a367474c))
- [**breaking**] Encode only data messages, and send control frames raw([2bb05d0](https://github.com/zheylmun/socketeer/commit/2bb05d08dad29286f48620e55dbc618e815aadb9))
- [**breaking**] Tell on_disconnected how the old connection ended([3dcc962](https://github.com/zheylmun/socketeer/commit/3dcc96219c265d1023715046a2814c296d522d08))
- [**breaking**] Rename on_disconnected to on_reconnecting([7c3c32c](https://github.com/zheylmun/socketeer/commit/7c3c32c6ea9ef5db8fee9770e224df25ef4e904c))

### Bug Fixes

- Name the URL in Error::UrlParse's message([7f0061e](https://github.com/zheylmun/socketeer/commit/7f0061e82390c7637fbca9c4b5469421caa7b957))
- Keep reading during every blocked write([d85d1e4](https://github.com/zheylmun/socketeer/commit/d85d1e446870d2ffd581795020b590e945effb67))
- Answer a Ping with a Pong echoing its payload([f8cc922](https://github.com/zheylmun/socketeer/commit/f8cc9220ce45b29c2649fc7f846845ef565c868c))
- Let go of the old connection before reconnecting([e9c6a0b](https://github.com/zheylmun/socketeer/commit/e9c6a0b9c6ada1058fa865f4b0398488ca75c77e))
- Require tracing for the echo_chat example([105f1a6](https://github.com/zheylmun/socketeer/commit/105f1a6fb28e79a6739c844569868c066d4992b6))

### Refactor

- [**breaking**] Export WebSocketStreamType only with mocking([3a72244](https://github.com/zheylmun/socketeer/commit/3a722445763b149f40c502cb4c7bf8cd8e67243c))
- Share inbound classification and encode-on-open with the handshake([c18be7e](https://github.com/zheylmun/socketeer/commit/c18be7e0de8004a2ec849102b747aaa3136b344d))

### Documentation

- Name MsgPackCodec without a link where it may not exist([04ccec9](https://github.com/zheylmun/socketeer/commit/04ccec96768c46ffb87f24ddc884ec7c1c4b66ea))
- Add a guide for upgrading from 0.5 to 0.6([11b16f1](https://github.com/zheylmun/socketeer/commit/11b16f13f4541bacb7ae6e9a1c531b825aefcc90))
- Say on_disconnected may hear any CloseReason([0972109](https://github.com/zheylmun/socketeer/commit/0972109b1c49bbf1cf2a115a5bbc04a7baf876b6))
- Link MsgPackCodec whether or not msgpack is enabled([7d95b04](https://github.com/zheylmun/socketeer/commit/7d95b048cf65e466eb110a9ef366f8b761583f7b))
- Point version-specific links at this release([0b72f7a](https://github.com/zheylmun/socketeer/commit/0b72f7a1f0a6e7bd9bf37ffe3863ff0b5f7ecd30))
- Describe on_disconnected's reason under # Arguments([722c225](https://github.com/zheylmun/socketeer/commit/722c2255eea5330cf449b407126d7de31af5723d))
- Say on_disconnected's reason is the one close ends with([e3719a6](https://github.com/zheylmun/socketeer/commit/e3719a611d51c423c965515d01d314490ea46721))
- Drop two 0.5 claims from the upgrade guide that 0.5 never had([2b433c6](https://github.com/zheylmun/socketeer/commit/2b433c653dfb0b6cfb8a44300f46f449749a4b95))
- Correct the upgrade guide on unanswered closes, close_with and zero intervals([6aab712](https://github.com/zheylmun/socketeer/commit/6aab71291aa87c76bbcf12c5a7229fb73deb1707))

### Testing

- Satisfy clippy::assert_is_empty on Rust 1.100([de56c3b](https://github.com/zheylmun/socketeer/commit/de56c3b2f7ebd0874f4ab02d10cdfcf997e92b97))
- Compile ticking_slow_reader only where its test runs([f5879d7](https://github.com/zheylmun/socketeer/commit/f5879d7d7df7fe492bf55a0fa0b518e7e32de1fa))
- Drop the review probe's stale note on the unanswered-close test([a2441ef](https://github.com/zheylmun/socketeer/commit/a2441ef3c9c89da056c91d5aaf4f45430edf9dcd))
- Read the reconnect handler's log once per check([2f85f70](https://github.com/zheylmun/socketeer/commit/2f85f7049febec855fb1a3825a1948efbaad9327))

### Miscellaneous Tasks

- Declare rust-version 1.88([9e75234](https://github.com/zheylmun/socketeer/commit/9e752342f0ada94ba959d0e22712d6e64be799e1))
- Run the full test suite, not only doctests, in the test job([b676313](https://github.com/zheylmun/socketeer/commit/b676313449307ab3947ec45df87c901c72fa0e52))
- Run the test job on macOS as well as Linux([88e8a3f](https://github.com/zheylmun/socketeer/commit/88e8a3f51b7f205756623788092b2f92a00a6e40))
- Report one Run Tests check across the test matrix([2c1dafa](https://github.com/zheylmun/socketeer/commit/2c1dafa033a5db4ac0bdd4aaf2d1a2fd94bb2e7a))
- Leave the unreleased CloseReason::Closing commit out of the changelog([c85da6b](https://github.com/zheylmun/socketeer/commit/c85da6b2eec19c5c67d648bf5024b97bbf5f3ffe))

## [0.5.0] - 2026-06-30

### Features

- Add Socketeer::split into cloneable Tx and receive Rx halves([dc7f9ff](https://github.com/zheylmun/socketeer/commit/dc7f9ff7a4c5bcca8b2beb7f49fe603bcd9c2801))
- Add fire-and-forget send_unconfirmed to SocketeerTx([35a9b8b](https://github.com/zheylmun/socketeer/commit/35a9b8bddc0a42ade8f1e8cce58bb25092b587e8))
- Implement Stream for SocketeerRx([7a3f80e](https://github.com/zheylmun/socketeer/commit/7a3f80e34e0609a6468d7c598e3a4e642f612294))
- Add SocketeerRx::reunite and ReuniteError([5eb9aa1](https://github.com/zheylmun/socketeer/commit/5eb9aa152014e688def240f425c7fad731cee1f5))
- Implement Stream for Socketeer([27f16d8](https://github.com/zheylmun/socketeer/commit/27f16d81e27a9ce94f07e7e15548fce3a5a609ca))
- Keep protocol alive under receive backpressure([d102d7a](https://github.com/zheylmun/socketeer/commit/d102d7af9492de32a2c7b6285f31ccbaa4bc8433))
- Raise default channel size to 256 and document backpressure([cc74966](https://github.com/zheylmun/socketeer/commit/cc749665456f8a61db318fadbb6dd9dd7bae148d))
- Re-export Message, Bytes, http, tungstenite, and WebSocketStreamType([f4b5453](https://github.com/zheylmun/socketeer/commit/f4b54532e1a7b237d1e576b78dc98718b5bb7369))
- [**breaking**] ConnectOptions builder with private fields, non_exhaustive([978b36a](https://github.com/zheylmun/socketeer/commit/978b36af0cbc041254cda55012f6aceef538cdce))
- [**breaking**] Mark Error #[non_exhaustive]([590d98e](https://github.com/zheylmun/socketeer/commit/590d98ea620098d6601962887580e776783b1df5))

### Bug Fixes

- Surface the real disconnect cause to the consumer([3b5c08f](https://github.com/zheylmun/socketeer/commit/3b5c08f0023390ba7009a07a658fca4ba42d288d))
- Align split-half CHANNEL_SIZE defaults to 256 and tighten docs([8caa0aa](https://github.com/zheylmun/socketeer/commit/8caa0aad7cf2fdf523d6061712f6c88108b1e58f))
- Export ConnectOptionsBuilder, correct header() doc, and strengthen test([12c034a](https://github.com/zheylmun/socketeer/commit/12c034a0f4e8e9bfb985ffc316e3d6315b76fbd5))

### Refactor

- Extract socket loop into its own module, move e2e tests to tests/([b7ec286](https://github.com/zheylmun/socketeer/commit/b7ec2861c151257bb6fdfb7d4a6a518e0a178215))
- Make TxChannelPayload response channel optional([7dc850c](https://github.com/zheylmun/socketeer/commit/7dc850c1cd857058219644431c23e527d5bbdf17))
- Share receive path between handle and split halves([4d84f9c](https://github.com/zheylmun/socketeer/commit/4d84f9c65eea9fb8ecb6e74858daf3123c8798eb))
- [**breaking**] Move backpressure_probe_server into the test suite([84b42fa](https://github.com/zheylmun/socketeer/commit/84b42fa15c47c082df3906538a4f33ec6d481a35))

### Documentation

- Design spec for backpressure without protocol starvation (PR 2)([d9c7088](https://github.com/zheylmun/socketeer/commit/d9c708860821e7247bf006ba2082dfb3b065b28c))
- Implementation plan for backpressure resilience (PR 2)([6a5dc4f](https://github.com/zheylmun/socketeer/commit/6a5dc4fbf3af3bb6f2f5825bba5fb90739582085))
- Design for public API cleanup (breaking)([049f0e0](https://github.com/zheylmun/socketeer/commit/049f0e00349f6a003f05c41fa8f19c8aac20f145))
- Implementation plan for public API cleanup([9dc41cb](https://github.com/zheylmun/socketeer/commit/9dc41cbcbadeb0de25a0db649282ba5f365d7419))

### Testing

- Cover concurrent cloned-Tx sends and ReuniteError Display/Error([9f0aaab](https://github.com/zheylmun/socketeer/commit/9f0aaabf0988746b22b3b18eea74e722e902cc8c))
- Add backpressure probe mock server([2420313](https://github.com/zheylmun/socketeer/commit/24203136d04083b69f3c20691d4f9ebae39c0c75))
- Cover backpressure delivery without keepalives([62fa77d](https://github.com/zheylmun/socketeer/commit/62fa77db47b770afdebc44ff25c80f7b0790eb28))
- Cover outgoing sends during backpressure([48d57c9](https://github.com/zheylmun/socketeer/commit/48d57c9f2cdbc3454fa79104c80121743f063907))

## [0.4.0] - 2026-05-08

### Features

- [**breaking**] Add Codec abstraction with JSON, MessagePack, and Raw codecs([efc1d5a](https://github.com/zheylmun/socketeer/commit/efc1d5a22e12a40d2584626f49e42930e9725902))

### Bug Fixes

- Mark Error::Codec inner as #[source]([ffdca32](https://github.com/zheylmun/socketeer/commit/ffdca32e38aed73c8b656590264da4337f83d848))
- Surface peer close as WebsocketClosed in HandshakeContext::recv([cd67288](https://github.com/zheylmun/socketeer/commit/cd6728804ae8229a0f7a62172c460022c59acb35))

### Testing

- Add coverage for Codec trait and new HandshakeContext paths([aeb3c89](https://github.com/zheylmun/socketeer/commit/aeb3c8964ae9a8d21fc67a4b31fb4a9700c7c525))
- Push coverage to 98% lines / 96% regions([09d7364](https://github.com/zheylmun/socketeer/commit/09d7364f9e0ee018c5d111335c912544a96eabed))
- Clarify raw-API test names and cover send_raw directly([b10d987](https://github.com/zheylmun/socketeer/commit/b10d98707a3a140daba6dc0fd8d0d41a3cd64ef7))

## [0.3.0] - 2026-04-10

### Features

- Add ConnectOptions, configurable keepalive, and connect_with([5467716](https://github.com/zheylmun/socketeer/commit/546771611b7dd83f8addd17ae1394a562a4c418b))
- Add send_raw and next_raw_message methods([3652f25](https://github.com/zheylmun/socketeer/commit/3652f25056e2aac9505fe767336ab2da080cb452))
- Add ConnectionHandler trait for lifecycle hooks([d3d1048](https://github.com/zheylmun/socketeer/commit/d3d1048f13e785ee9dd7d3acf04faeab73b8cbdb))

### Bug Fixes

- *(ci)* Enable all features for coverage so tests are included([142abe8](https://github.com/zheylmun/socketeer/commit/142abe8d17cf624da5cf29856a1783d6ecdd3b80))

### Testing

- Add auth_echo_server and tests for new features([7f9cbfe](https://github.com/zheylmun/socketeer/commit/7f9cbfea0d35c1059560925e9ac78b97a30da489))

### Miscellaneous Tasks

- Bump version to 0.3.0, update README([4c74ff7](https://github.com/zheylmun/socketeer/commit/4c74ff72cf1f6585883992952bb8b3636c15746a))
