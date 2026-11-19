import 'dart:async';
import 'dart:convert';

import 'package:flutter_libmwc/lib.dart';
import 'package:flutter_libmwc/models/transaction.dart';
import 'package:flutter_test/flutter_test.dart';

void main() {
  test('native errors are recognized only at the start of a result', () {
    expect(isMwcNativeError('Error wallet unavailable'), isTrue);
    expect(isMwcNativeError('  ERROR: wallet unavailable'), isTrue);
    expect(
      isMwcNativeError(jsonEncode({'message': 'no error occurred'})),
      isFalse,
    );
  });

  test('structured native decode failures are recognized', () {
    expect(
      isMwcDecodeFailure(
        jsonEncode({'slate_json': '', 'success': false, 'error': 'invalid'}),
      ),
      isTrue,
    );
    expect(isMwcDecodeFailure(jsonEncode({'slate_json': '{}'})), isFalse);
  });

  test('null native messages remain null', () {
    final message = Message.fromJson({
      'id': '1',
      'public_key': 'key',
      'message': null,
      'message_sig': null,
    });

    expect(message.message, isNull);
    expect(message.messageSig, isNull);
  });

  test('finalize metadata reports whether the transaction was posted', () {
    expect(
      parseMwcFinalizePosted(jsonEncode(['payload', '{"posted":false}'])),
      isFalse,
    );
    expect(
      parseMwcFinalizePosted(jsonEncode(['payload', '{"posted":true}'])),
      isTrue,
    );
  });

  test('legacy finalize metadata remains compatible', () {
    expect(
      parseMwcFinalizePosted(jsonEncode(['payload', '{"slate_msg":""}'])),
      isTrue,
    );
    expect(
      parseMwcFinalizePosted(jsonEncode(['payload', r'{\"slate_msg\": \"\"}'])),
      isTrue,
    );
  });

  test('the native listener reports why it cannot start', () async {
    await expectLater(
      Libmwc.startMwcMqsListener(
        wallet: 'not a wallet handle',
        mwcmqsConfig: jsonEncode({
          'mwcmqs_domain': 'localhost',
          'mwcmqs_port': 1,
        }),
      ),
      throwsA(contains('expected')),
    );
    expect(ListenerManager.pointer, isNull);
  });

  group('MWCMQS listener', () {
    late _FakeListenerNative native;
    late Duration now;

    setUp(() {
      native = _FakeListenerNative();
      now = Duration.zero;
      Libmwc.listenerNative = native;
      Libmwc.listenerElapsed = () => now;
      Libmwc.listenerStartSettle = Duration.zero;
      Libmwc.listenerPollInterval = Duration.zero;
    });

    tearDown(() {
      Libmwc.listenerNative = const MwcMqsListenerNative();
      Libmwc.listenerElapsed = () => Duration.zero;
      Libmwc.listenerStartTimeout = const Duration(seconds: 10);
      Libmwc.listenerStartSettle = const Duration(seconds: 2);
      Libmwc.listenerPollInterval = const Duration(milliseconds: 100);
      ListenerManager.pointer = null;
      ListenerManager.wallet = null;
      ListenerManager.preferredWallet = null;
      ListenerManager.preferredWalletSeen = null;
      ListenerManager.lastExitError = null;
    });

    Future<MwcMqsListenerStartResult> start(
      String wallet, {
      bool allowTakeover = false,
    }) =>
        Libmwc.startMwcMqsListener(
          wallet: wallet,
          mwcmqsConfig: '{}',
          allowTakeover: allowTakeover,
        );

    test('a running listener is reused by its wallet', () async {
      expect(await start('a'), MwcMqsListenerStartResult.started);
      expect(await start('a'), MwcMqsListenerStartResult.reused);
      expect(native.started, ['a']);
      expect(ListenerManager.owns('a'), isTrue);
    });

    test('a background start keeps another wallet\'s running listener',
        () async {
      await start('a');
      expect(await start('b'), MwcMqsListenerStartResult.keptOtherWallet);
      expect(native.started, ['a']);
      expect(ListenerManager.owns('a'), isTrue);
    });

    test('a background start replaces a listener that has stopped', () async {
      await start('a');
      native.statuses[ListenerManager.pointer!.address] =
          MwcMqsListenerStatus.exited;

      expect(await start('b'), MwcMqsListenerStartResult.started);
      expect(native.started, ['a', 'b']);
      expect(ListenerManager.owns('b'), isTrue);
    });

    test('a takeover replaces another wallet and becomes preferred', () async {
      await start('a');
      expect(
        await start('b', allowTakeover: true),
        MwcMqsListenerStartResult.started,
      );
      expect(native.stopped, [1]);
      expect(ListenerManager.owns('b'), isTrue);
      expect(ListenerManager.preferredWallet, 'b');
    });

    test('a failed takeover does not make the wallet preferred', () async {
      native.startStatus = MwcMqsListenerStatus.exited;
      native.exitError = 'relay unreachable';

      await expectLater(
        start('a', allowTakeover: true),
        throwsA(contains('relay unreachable')),
      );
      expect(ListenerManager.preferredWallet, isNull);
      expect(ListenerManager.pointer, isNull);

      native.startStatus = MwcMqsListenerStatus.running;
      expect(await start('b'), MwcMqsListenerStartResult.started);
    });

    test('the preferred wallet keeps priority only while it is in use',
        () async {
      await start('a', allowTakeover: true);
      native.statuses[ListenerManager.pointer!.address] =
          MwcMqsListenerStatus.exited;

      expect(
        await start('b'),
        MwcMqsListenerStartResult.deferredToPreferredWallet,
      );

      // The preferred wallet's health checks renew its priority.
      now += const Duration(minutes: 4);
      native.startStatus = MwcMqsListenerStatus.exited;
      await expectLater(start('a'), throwsA(anything));
      now += const Duration(minutes: 4);
      expect(
        await start('b'),
        MwcMqsListenerStartResult.deferredToPreferredWallet,
      );

      // A handle that is no longer used, such as one replaced by reopening
      // the wallet, stops blocking other wallets.
      native.startStatus = MwcMqsListenerStatus.running;
      now += const Duration(minutes: 5);
      expect(await start('b'), MwcMqsListenerStartResult.started);
      expect(ListenerManager.owns('b'), isTrue);
    });

    test('a listener that is still stopping stays registered', () async {
      await start('a');
      final first = ListenerManager.pointer!.address;
      native.stopCompletes = false;

      expect(await Libmwc.stopMwcMqsListener(wallet: 'a'), isFalse);
      expect(ListenerManager.pointer?.address, first);
      expect(ListenerManager.owns('a'), isTrue);

      await expectLater(start('b'), throwsA(contains('still stopping')));
      expect(native.started, ['a']);
      expect(ListenerManager.owns('a'), isTrue);

      native.stopCompletes = true;
      expect(await start('b'), MwcMqsListenerStartResult.started);
      expect(native.stopped, [first, first, first]);
      expect(ListenerManager.owns('b'), isTrue);
    });

    test('a takeover whose previous listener is still stopping keeps the slot',
        () async {
      await start('b', allowTakeover: true);
      native.stopCompletes = false;

      await expectLater(
        start('a', allowTakeover: true),
        throwsA(contains('still stopping')),
      );
      expect(ListenerManager.preferredWallet, 'a');
      expect(ListenerManager.owns('b'), isTrue);

      // b's health check no longer reclaims the slot; a's retry takes it.
      expect(
        await start('b'),
        MwcMqsListenerStartResult.deferredToPreferredWallet,
      );
      native.stopCompletes = true;
      expect(await start('a'), MwcMqsListenerStartResult.started);
      expect(ListenerManager.owns('a'), isTrue);
    });

    test('a worker that starts running near the timeout gets its settle time',
        () async {
      Libmwc.listenerStartSettle = const Duration(seconds: 2);
      native.onStatus = (address, polls) {
        now += const Duration(seconds: 1);
        return polls < 9
            ? MwcMqsListenerStatus.starting
            : MwcMqsListenerStatus.running;
      };

      expect(await start('a'), MwcMqsListenerStartResult.started);
      expect(native.stopped, isEmpty);
    });

    test('a listener this isolate did not start is replaced', () async {
      // As after a hot restart: the native listener runs, Dart state is new.
      native.statuses[native.start('old', '{}')] =
          MwcMqsListenerStatus.running;

      expect(await start('a'), MwcMqsListenerStartResult.started);
      expect(native.stopped, [1]);
      expect(native.started, ['old', 'a']);
      expect(ListenerManager.owns('a'), isTrue);
    });

    test('a leftover listener that is still stopping blocks a new one',
        () async {
      native.start('old', '{}');
      native.stopCompletes = false;

      await expectLater(start('a'), throwsA(contains('still stopping')));
      expect(native.started, ['old']);
      expect(ListenerManager.pointer?.address, 1);

      native.stopCompletes = true;
      expect(await start('a'), MwcMqsListenerStartResult.started);
    });

    test('why a listener ended on its own is kept', () async {
      await start('a');
      native.exitError = 'relay unreachable';
      native.statuses[1] = MwcMqsListenerStatus.exited;

      expect(await start('a'), MwcMqsListenerStartResult.started);
      expect(ListenerManager.lastExitError, 'relay unreachable');
    });

    test('a start failure reports the native error', () async {
      native.startStatus = MwcMqsListenerStatus.exited;
      native.exitError = 'Error starting MWCMQS listener: wallet locked';

      await expectLater(start('a'), throwsA(contains('wallet locked')));
      expect(ListenerManager.pointer, isNull);
    });

    test('a worker that stops within the settle time is not reported started',
        () async {
      Libmwc.listenerStartSettle = const Duration(seconds: 2);
      native.exitError = 'relay unreachable';
      native.onStatus = (address, polls) {
        now += const Duration(milliseconds: 500);
        return polls < 2
            ? MwcMqsListenerStatus.running
            : MwcMqsListenerStatus.exited;
      };

      await expectLater(start('a'), throwsA(contains('relay unreachable')));
      expect(ListenerManager.pointer, isNull);
    });

    test('a worker that never runs times out and is stopped', () async {
      native.startStatus = MwcMqsListenerStatus.starting;
      native.onStatus = (address, polls) {
        now += const Duration(seconds: 1);
        return MwcMqsListenerStatus.starting;
      };

      await expectLater(start('a'), throwsA(contains('did not start')));
      expect(native.stopped, [1]);
      expect(ListenerManager.pointer, isNull);
    });

    test('stopping waits for the native stop without holding the wallet mutex',
        () async {
      await start('a');
      native.stopGate = Completer<void>();

      final stopping = Libmwc.stopMwcMqsListener(wallet: 'a');
      await Libmwc.m.protect(() async {});
      expect(ListenerManager.owns('a'), isTrue);

      native.stopGate!.complete();
      expect(await stopping, isTrue);
      expect(ListenerManager.pointer, isNull);
    });

    test('wallet exit releases priority without owning the listener',
        () async {
      ListenerManager.preferredWallet = 'a';
      ListenerManager.preferredWalletSeen = now;

      expect(
        await Libmwc.stopMwcMqsListener(
          wallet: 'a',
          releasePreference: true,
        ),
        isFalse,
      );
      expect(ListenerManager.preferredWallet, isNull);
    });
  });
}

class _FakeListenerNative implements MwcMqsListenerNative {
  int _next = 1;
  int startStatus = MwcMqsListenerStatus.running;
  String? exitError;
  bool stopCompletes = true;
  Completer<void>? stopGate;
  int Function(int address, int polls)? onStatus;

  final started = <String>[];
  final stopped = <int>[];
  final statuses = <int, int>{};
  final _polls = <int, int>{};

  @override
  int start(String wallet, String mwcmqsConfig) {
    started.add(wallet);
    final address = _next++;
    statuses[address] = startStatus;
    return address;
  }

  @override
  int current() => statuses.keys.isEmpty ? 0 : statuses.keys.last;

  @override
  int status(int listener) {
    final polls = _polls[listener] ?? 0;
    _polls[listener] = polls + 1;
    final custom = onStatus;
    if (custom != null && statuses.containsKey(listener)) {
      return statuses[listener] = custom(listener, polls);
    }
    return statuses[listener] ?? MwcMqsListenerStatus.exited;
  }

  @override
  Future<({bool stopped, String? error})> stop(int listener) async {
    stopped.add(listener);
    await stopGate?.future;
    if (!stopCompletes) {
      statuses[listener] = MwcMqsListenerStatus.stopping;
      return (stopped: false, error: null);
    }
    final exited = statuses.remove(listener) == MwcMqsListenerStatus.exited;
    return (stopped: true, error: exited ? exitError : null);
  }
}
