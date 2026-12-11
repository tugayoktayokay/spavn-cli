def initials(name):
    """'ada king lovelace' -> 'A.K.L.'"""
    parts = name.split()
    return "".join(p[0].upper() + "." for p in parts[:-1])
