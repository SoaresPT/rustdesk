import 'dart:convert';
import 'dart:math';
import 'dart:ui' as ui;

import 'package:flutter/gestures.dart';
import 'package:flutter/widgets.dart';
import 'package:flutter_hbb/common.dart' show SessionID;
import 'package:flutter_hbb/consts.dart';
import 'package:flutter_hbb/generated_bridge.dart';
import 'package:flutter_hbb/models/input_model.dart';
import 'package:flutter_hbb/models/model.dart';
import 'package:flutter_hbb/models/platform_model.dart';
import 'package:flutter_test/flutter_test.dart';
import 'package:uuid/uuid.dart';

class _Binding extends Fake implements RustdeskImpl {
  final pointers = <Map<String, dynamic>>[];
  final mice = <Map<String, dynamic>>[];

  @override
  Future<void> sessionSendPointer(
      {required UuidValue sessionId, required String msg, dynamic hint}) async {
    pointers.add(json.decode(msg));
  }

  @override
  Future<void> sessionSendMouse(
      {required UuidValue sessionId, required String msg, dynamic hint}) async {
    mice.add(json.decode(msg));
  }
}

class _FfiModel extends Fake implements FfiModel {
  @override
  final pi = PeerInfo();
  @override
  Rect? get rect => const Rect.fromLTWH(0, 0, 1920, 1080);
  @override
  bool get viewOnly => false;
  @override
  bool get showMyCursor => false;
  @override
  bool get keyboard => true;
}

class _Canvas extends Fake implements CanvasModel {
  @override
  double get x => 0;
  @override
  double get y => 0;
  @override
  double get scale => 1;
  @override
  double get scrollX => 0;
  @override
  double get scrollY => 0;
  @override
  ScrollStyle get scrollStyle => ScrollStyle.scrollauto;
  @override
  Size get size => const Size(1920, 1080);
  @override
  double get devicePixelRatio => 1;
  @override
  double getAdjustY() => 0;
  @override
  void updateLocalCursor(double x, double y) {}
  @override
  void moveDesktopMouse(double x, double y) {}
}

class _Cursor extends Fake implements CursorModel {
  @override
  bool gotMouseControl = true;
  @override
  bool get isPeerControlProtected => false;
}

class _Session extends Fake implements FFI {
  @override
  final String id = 'pen-peer';
  @override
  final SessionID sessionId = const Uuid().v4obj();
  @override
  final ffiModel = _FfiModel();
  @override
  final canvasModel = _Canvas();
  @override
  final cursorModel = _Cursor();
  @override
  ConnType connType = ConnType.defaultConn;
}

PointerDownEvent _stylusDown(Offset position,
    {double pressure = 0.5, int buttons = kStylusContact}) {
  return PointerDownEvent(
    kind: ui.PointerDeviceKind.stylus,
    position: position,
    pressure: pressure,
    pressureMin: 0,
    pressureMax: 1,
    buttons: buttons,
  );
}

void main() {
  TestWidgetsFlutterBinding.ensureInitialized();
  late _Binding binding;
  late _Session session;
  late InputModel input;

  setUp(() {
    binding = _Binding();
    platformFFI.setBindingForTesting(binding);
    session = _Session();
    input = InputModel(WeakReference(session));
  });
  tearDown(() => input.disposeRelativeMouseMode());

  test('stylus becomes a pen event with pressure when the peer supports pen',
      () {
    session.ffiModel.pi.features.pen = true;
    final position =
        Offset(100 + CanvasModel.leftToEdge, 200 + CanvasModel.topToEdge);

    input.onPointDownImage(_stylusDown(position));

    expect(binding.mice, isEmpty);
    final evt = binding.pointers.single;
    expect(evt['k'], kPointerEventKindPen);
    expect(evt['v']['t'], kPenEventTypeDown);
    final v = evt['v']['v'];
    expect(v['x'], 100);
    expect(v['y'], 200);
    expect(v['pressure'], kPenMaxPressure ~/ 2);
    expect(v['buttons'], kPenButtonTip);
  });

  test('eraser end and barrel button are reported as pen buttons', () {
    session.ffiModel.pi.features.pen = true;

    input.onPointMoveImage(PointerMoveEvent(
      kind: ui.PointerDeviceKind.invertedStylus,
      position: Offset(50 + CanvasModel.leftToEdge, 50 + CanvasModel.topToEdge),
      pressure: 1,
      pressureMin: 0,
      pressureMax: 1,
      buttons: kStylusContact | kPrimaryStylusButton,
    ));

    final v = binding.pointers.single['v']['v'];
    expect(v['buttons'], kPenButtonTip | kPenButtonBarrel | kPenButtonEraser);
    expect(v['pressure'], kPenMaxPressure);
  });

  test('hover carries no pressure', () {
    session.ffiModel.pi.features.pen = true;

    input.onPointHoverImage(PointerHoverEvent(
      kind: ui.PointerDeviceKind.stylus,
      position: Offset(10 + CanvasModel.leftToEdge, 10 + CanvasModel.topToEdge),
      pressure: 0.7,
      pressureMin: 0,
      pressureMax: 1,
    ));

    final evt = binding.pointers.single['v'];
    expect(evt['t'], kPenEventTypeHover);
    expect(evt['v']['pressure'], 0);
    expect(evt['v']['buttons'], 0);
  });

  test('stylus keeps the old path when the peer has no pen support', () {
    session.ffiModel.pi.features.pen = false;

    input.onPointDownImage(_stylusDown(const Offset(100, 200)));

    expect(binding.pointers, isEmpty);
    expect(binding.mice, isEmpty);
  });

  test('tilt is split into X and Y degrees', () {
    final flat = PointerHoverEvent(
      kind: ui.PointerDeviceKind.stylus,
      tilt: 0,
    );
    expect(InputModel.penTilt(flat), (0, 0));

    // 45 degrees from vertical, leaning towards the right of the screen.
    final right = PointerHoverEvent(
      kind: ui.PointerDeviceKind.stylus,
      tilt: pi / 4,
      orientation: pi / 2,
    );
    expect(InputModel.penTilt(right), (45, 0));

    // Leaning towards the top of the screen: negative Y tilt.
    final up = PointerHoverEvent(
      kind: ui.PointerDeviceKind.stylus,
      tilt: pi / 4,
      orientation: 0,
    );
    expect(InputModel.penTilt(up), (0, -45));
  });
}
