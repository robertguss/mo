a = 1e-6
b = 6.022e23
c = 1_000.5E+3
d = 0x1e
e = 1..10
f = 1.to_text
g = b'a'
h = b'\n'
i = b'\r'
j = b'\t'
k = b'\\'
l = b'\''
m = b'\0'
n = b'\xFF'
fn check(x: Byte) : Text
  case x
    b'a': "a"
    b'\x00': "nul"
    _: "other"
  end
end
