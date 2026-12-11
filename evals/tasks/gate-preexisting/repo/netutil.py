def parse_port(text):
    n = int(text)
    if n < 0 or n > 65536:
        raise ValueError("bad port")
    return n
